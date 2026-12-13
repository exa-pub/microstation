//! The session's world in the replay: an in-memory WebSocket stream that the replay writes the
//! server's events into and that keeps what the session sends, a speaker that plays as the
//! capture says the device's did, and the server's events made again from their records.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use grokvoice::call::PlayoutSink;
use grokvoice::{Clock, Connector, Rng, RxOffload, Target};

// ------------------------------------------------------------------------------- the stream

/// Both directions of the line.
#[derive(Default)]
pub struct Line {
    /// Bytes for the session to read.
    pub input: VecDeque<u8>,
    upgraded: bool,
    /// Bytes the session wrote after the upgrade, not yet whole frames.
    partial: Vec<u8>,
    /// The session's text frames (unmasked), in order.
    pub sent: Vec<String>,
}

pub struct MemStream(pub Rc<RefCell<Line>>);

impl RxOffload for MemStream {}

#[derive(Debug)]
pub struct Never;

impl std::fmt::Display for Never {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("never")
    }
}

impl std::error::Error for Never {}

impl embedded_io_async::Error for Never {
    fn kind(&self) -> embedded_io_async::ErrorKind {
        embedded_io_async::ErrorKind::Other
    }
}

impl embedded_io_async::ErrorType for MemStream {
    type Error = Never;
}

impl embedded_io_async::Read for MemStream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Never> {
        // (nothing to read: pending until the replay writes the next event)
        core::future::poll_fn(|_| {
            let mut line = self.0.borrow_mut();
            if line.input.is_empty() {
                return core::task::Poll::Pending;
            }
            let n = buf.len().min(line.input.len());
            for (b, x) in buf.iter_mut().zip(line.input.drain(..n)) {
                *b = x;
            }
            core::task::Poll::Ready(Ok(n))
        })
        .await
    }
}

impl embedded_io_async::Write for MemStream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Never> {
        let mut line = self.0.borrow_mut();
        if !line.upgraded {
            let text = String::from_utf8_lossy(buf);
            let at = text.find("Sec-WebSocket-Key: ").expect("the upgrade");
            let key = &text[at + 19..at + 19 + 24];
            let accept = grokvoice::ws::accept_key(key.as_bytes());
            let answer = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                std::str::from_utf8(&accept).unwrap()
            );
            line.input.extend(answer.as_bytes());
            line.upgraded = true;
            return Ok(buf.len());
        }
        line.partial.extend_from_slice(buf);
        loop {
            let b = &line.partial;
            if b.len() < 2 {
                break;
            }
            let (len, mut at) = match b[1] & 0x7F {
                126 if b.len() >= 4 => (usize::from(u16::from_be_bytes([b[2], b[3]])), 4),
                127 if b.len() >= 10 => (
                    u64::from_be_bytes(b[2..10].try_into().unwrap()) as usize,
                    10,
                ),
                126 | 127 => break,
                n => (usize::from(n), 2),
            };
            if b.len() < at + 4 + len {
                break;
            }
            let mask = [b[at], b[at + 1], b[at + 2], b[at + 3]];
            at += 4;
            let payload: Vec<u8> = b[at..at + len]
                .iter()
                .enumerate()
                .map(|(i, x)| x ^ mask[i % 4])
                .collect();
            let text = b[0] & 0x0F == 1;
            line.partial.drain(..at + len);
            if text {
                line.sent
                    .push(String::from_utf8_lossy(&payload).into_owned());
            }
        }
        Ok(buf.len())
    }

    async fn flush(&mut self) -> Result<(), Never> {
        Ok(())
    }
}

/// Hands out its one stream.
pub struct OneShot(pub Option<MemStream>);

impl Connector for OneShot {
    type Stream = MemStream;
    type Error = &'static str;

    async fn connect(&mut self, _target: &Target<'_>) -> Result<MemStream, &'static str> {
        self.0.take().ok_or("already connected")
    }
}

pub struct Xorshift(pub u64);

impl Rng for Xorshift {
    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            *b = self.0 as u8;
        }
    }
}

pub struct NoClock;

impl Clock for NoClock {
    fn unix_millis(&self) -> u64 {
        0
    }
}

/// One server event as a WebSocket text frame (unmasked).
pub fn ws_text(out: &mut VecDeque<u8>, text: &str) {
    out.push_back(0x81);
    match text.len() {
        n if n < 126 => out.push_back(n as u8),
        n if n < 65536 => {
            out.push_back(126);
            out.extend((n as u16).to_be_bytes());
        }
        n => {
            out.push_back(127);
            out.extend((n as u64).to_be_bytes());
        }
    }
    out.extend(text.as_bytes());
}

// ------------------------------------------------------------------------------ the speaker

/// The device's playout as its records say (`PLAY_POP`): what it played, whether it ran out,
/// its level. What is queued is what the session pushed and was not played (or dropped: by a
/// flush, or when the device's playout ran out). And what the session did to it (ducks,
/// flushes).
#[derive(Default)]
pub struct Speaker {
    pub played: u64,
    pub pushed: u64,
    pub dropped: u64,
    pub idle: bool,
    pub level: u16,
    pub ducked: bool,
    /// (what the session did, for the replay's decisions)
    pub acts: Vec<&'static str>,
}

impl Speaker {
    /// A `PLAY_POP` record: `n` samples taken, `real` of them audio, `queued` left.
    pub fn popped(&mut self, n: u32, queued: u32, real: u32, level: u16) {
        self.played += u64::from(real);
        // (the playout is idle once it hands out less than it was asked for and has nothing
        // left: what the session thinks is still queued is not there)
        self.idle = queued == 0 && real < n;
        if self.idle {
            self.dropped = self.pushed.saturating_sub(self.played);
        }
        self.level = level;
    }

    fn queued(&self) -> usize {
        self.pushed.saturating_sub(self.played + self.dropped) as usize
    }
}

pub struct ReplaySink(pub Rc<RefCell<Speaker>>);

impl PlayoutSink for ReplaySink {
    fn free(&self) -> usize {
        1 << 24
    }
    fn push(&mut self, samples: &[i16]) {
        let mut s = self.0.borrow_mut();
        s.pushed += samples.len() as u64;
        s.idle = false;
    }
    fn end_of_stream(&mut self) {}
    fn flush(&mut self) {
        let mut s = self.0.borrow_mut();
        s.dropped = s.pushed.saturating_sub(s.played);
        s.acts.push("flush");
    }
    fn queued(&self) -> usize {
        self.0.borrow().queued()
    }
    fn played(&self) -> u64 {
        self.0.borrow().played
    }
    fn is_idle(&self) -> bool {
        self.0.borrow().idle
    }
    fn level(&self) -> u16 {
        self.0.borrow().level
    }
    fn duck(&mut self, on: bool) {
        let mut s = self.0.borrow_mut();
        if s.ducked != on {
            s.acts.push(if on { "duck" } else { "unduck" });
        }
        s.ducked = on;
    }
}

// --------------------------------------------------------------------------- server events

/// Makes the server's events again from their records (`EVENT`: the kind's number, audio
/// samples, `audio_start_ms`/`audio_end_ms`). Ids are numbered; texts are placeholders; the
/// audio is silence of the recorded length (the speaker's real sound is in the reference).
#[derive(Default)]
pub struct Events {
    responses: u32,
    turns: u32,
}

impl Events {
    /// The event of kind `kind` (`grokvoice::realtime::EventKind as u8`), if the replay
    /// needs it.
    pub fn make(&mut self, kind: u32, samples: u32, ms1: u32) -> Option<String> {
        let (r, u) = (self.responses, self.turns);
        let ms = ms1.checked_sub(1);
        let with_ms = |key: &str| ms.map_or(String::new(), |m| format!(r#","{key}":{m}"#));
        Some(match kind {
            0 => r#"{"type":"session.created","session":{"id":"sess_replay"}}"#.into(),
            1 => r#"{"type":"session.updated","session":{"id":"sess_replay"}}"#.into(),
            2 => r#"{"type":"conversation.created","conversation":{"id":"conv_replay"}}"#.into(),
            3 => {
                self.responses += 1;
                let r = self.responses;
                format!(
                    r#"{{"type":"response.created","response":{{"id":"resp_{r}","status":"in_progress"}}}}"#
                )
            }
            4 => format!(
                r#"{{"type":"response.done","response":{{"id":"resp_{r}","status":"completed"}}}}"#
            ),
            5 => {
                let pcm = vec![0u8; samples as usize * 2];
                format!(
                    r#"{{"type":"response.output_audio.delta","response_id":"resp_{r}","item_id":"item_{r}","content_index":0,"delta":"{}"}}"#,
                    b64(&pcm)
                )
            }
            6 => format!(
                r#"{{"type":"response.output_audio.done","response_id":"resp_{r}","item_id":"item_{r}"}}"#
            ),
            7 => format!(
                r#"{{"type":"response.output_audio_transcript.delta","response_id":"resp_{r}","item_id":"item_{r}","delta":"..."}}"#
            ),
            8 => format!(
                r#"{{"type":"response.output_audio_transcript.done","response_id":"resp_{r}","item_id":"item_{r}","transcript":"..."}}"#
            ),
            9 => {
                self.turns += 1;
                let u = self.turns;
                format!(
                    r#"{{"type":"input_audio_buffer.speech_started","item_id":"user_{u}"{}}}"#,
                    with_ms("audio_start_ms")
                )
            }
            10 => format!(
                r#"{{"type":"input_audio_buffer.speech_stopped","item_id":"user_{u}"{}}}"#,
                with_ms("audio_end_ms")
            ),
            11 => format!(
                r#"{{"type":"conversation.item.input_audio_transcription.completed","item_id":"user_{u}","transcript":"..."}}"#
            ),
            // (interim texts, failed transcriptions, items, tools, errors and pings change
            // nothing on the way up)
            _ => return None,
        })
    }
}

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let v = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for (i, sh) in [18, 12, 6, 0].into_iter().enumerate() {
            out.push(if i <= c.len() {
                T[(v >> sh) as usize & 63] as char
            } else {
                '='
            });
        }
    }
    out
}
