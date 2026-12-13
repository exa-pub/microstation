//! The receive side of a call as a stream processor: plaintext in pieces of any size →
//! WebSocket frames → JSON events → base64 → PCM straight into the playout.
//!
//! [`Downlink::feed`] takes whatever piece of the stream it is given (a TCP segment's
//! plaintext, in the frame it arrived in) and goes as far as it can; a WebSocket header, a
//! JSON event or a base64 quantum may be split anywhere. Bot audio goes into the playout as it
//! is decoded; audio of an answer that was cut off is skipped without being decoded. What the
//! session has to act on — events, caption pieces, pings, the close frame, the end of the
//! stream — goes through a small queue ([`Queue`]) to the session, which may run on another
//! core: the downlink is what a platform runs where the frames arrive
//! ([`crate::net::RxOffload`]), or what the session itself runs over the bytes it reads.
//!
//! When the playout is full, or the queue has no room, `feed` takes less than it was offered;
//! the rest is offered again later (it stays in its frame).
use alloc::boxed::Box;
use alloc::sync::Arc;
use core::cell::RefCell;
use core::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use core::task::{Poll, Waker};

use audiokit::b64;
use audiokit::pcm::LeDecoder;
use audiokit::resample::Resampler;
use critical_section::Mutex;
use embassy_time::Instant;

use crate::playout::PlayoutSink;
use crate::net::PlainRx;
use crate::realtime::{EventKind, EventParser, Item};
use crate::ws::{FrameDecoder, WsItem};

/// Kinds of queue records.
pub(crate) mod tag {
    /// A complete server event (its text in the `TEXT` records before it).
    pub const EVENT: u8 = 1;
    /// A piece of the next event's text (transcript, tool arguments, error message).
    pub const TEXT: u8 = 2;
    /// A piece of bot caption text.
    pub const CAPTION: u8 = 3;
    /// Bot audio is flowing into the playout (samples so far in the current event).
    pub const AUDIO: u8 = 4;
    pub const PING: u8 = 5;
    /// Close frame: code (2 bytes, little-endian), reason.
    pub const CLOSE: u8 = 6;
    /// The WebSocket stream is broken (protocol error).
    pub const WS_ERROR: u8 = 7;
}

/// Largest record payload.
pub(crate) const RECORD_MAX: usize = 400;
/// Room the downlink wants in the queue before it parses on.
const ROOM: usize = RECORD_MAX + 3;
/// Text bytes per `TEXT` record.
const TEXT_CHUNK: usize = 256;
/// `AUDIO` records at most this often.
const AUDIO_EVERY_US: u64 = 10_000;

/// A single-producer, single-consumer queue of records between the downlink and the session
/// (which may be on different cores). The indices, the waker and the control words are in
/// this small object (internal RAM on the station, by its size); the bytes in `data`.
pub struct Queue {
    head: AtomicU32,
    tail: AtomicU32,
    /// The session asks to drop the audio of its `n`-th response (1-based; 0: none).
    pub(crate) cut: AtomicU32,
    /// Bytes fed to the downlink so far (wrapping).
    pub(crate) fed: AtomicU32,
    /// The stream has ended: 1 the peer closed it, 2 it failed.
    pub(crate) ended: AtomicU8,
    waker: Mutex<RefCell<Option<Waker>>>,
    data: Box<[AtomicU8]>,
}

impl Queue {
    pub fn new(bytes: usize) -> Self {
        Self {
            head: AtomicU32::new(0),
            tail: AtomicU32::new(0),
            cut: AtomicU32::new(0),
            fed: AtomicU32::new(0),
            ended: AtomicU8::new(0),
            waker: Mutex::new(RefCell::new(None)),
            data: (0..bytes.max(2 * ROOM)).map(|_| AtomicU8::new(0)).collect(),
        }
    }

    fn cap(&self) -> u32 {
        self.data.len() as u32
    }

    pub(crate) fn room(&self) -> usize {
        let used = self
            .tail
            .load(Ordering::Relaxed)
            .wrapping_sub(self.head.load(Ordering::Acquire));
        (self.cap() - used) as usize
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.head.load(Ordering::Relaxed) == self.tail.load(Ordering::Acquire)
    }

    fn put(&self, at: u32, b: u8) {
        self.data[(at % self.cap()) as usize].store(b, Ordering::Relaxed);
    }

    fn get(&self, at: u32) -> u8 {
        self.data[(at % self.cap()) as usize].load(Ordering::Relaxed)
    }

    /// Appends a record (all of it or nothing); wakes the session.
    pub(crate) fn push(&self, tag: u8, parts: &[&[u8]]) -> bool {
        let len: usize = parts.iter().map(|p| p.len()).sum();
        debug_assert!(len <= RECORD_MAX);
        if self.room() < len + 3 {
            return false;
        }
        let mut at = self.tail.load(Ordering::Relaxed);
        for b in [tag, len as u8, (len >> 8) as u8] {
            self.put(at, b);
            at = at.wrapping_add(1);
        }
        for p in parts {
            for &b in *p {
                self.put(at, b);
                at = at.wrapping_add(1);
            }
        }
        self.tail.store(at, Ordering::Release);
        self.wake();
        true
    }

    /// Copies the oldest record into `out`: its tag, its length, and the position to
    /// [`Queue::commit`] when it has been dealt with.
    pub(crate) fn peek(&self, out: &mut [u8; RECORD_MAX]) -> Option<(u8, usize, u32)> {
        let head = self.head.load(Ordering::Relaxed);
        if head == self.tail.load(Ordering::Acquire) {
            return None;
        }
        let tag = self.get(head);
        let len = usize::from(self.get(head.wrapping_add(1)))
            | usize::from(self.get(head.wrapping_add(2))) << 8;
        for (i, b) in out[..len].iter_mut().enumerate() {
            *b = self.get(head.wrapping_add(3 + i as u32));
        }
        Some((tag, len, head.wrapping_add(3 + len as u32)))
    }

    pub(crate) fn commit(&self, next: u32) {
        self.head.store(next, Ordering::Release);
    }

    /// How the stream ended, once everything before was dealt with: `Some(false)` the peer
    /// closed it, `Some(true)` it failed.
    pub(crate) fn ended(&self) -> Option<bool> {
        match self.ended.load(Ordering::Acquire) {
            0 => None,
            e => Some(e == 2),
        }
    }

    fn wake(&self) {
        if let Some(w) = critical_section::with(|cs| self.waker.borrow_ref_mut(cs).take()) {
            w.wake();
        }
    }

    /// Ready when there is a record.
    pub(crate) async fn wait(&self) {
        core::future::poll_fn(|cx| {
            if !self.is_empty() {
                return Poll::Ready(());
            }
            critical_section::with(|cs| {
                let mut w = self.waker.borrow_ref_mut(cs);
                if !w.as_ref().is_some_and(|w| w.will_wake(cx.waker())) {
                    *w = Some(cx.waker().clone());
                }
            });
            if self.is_empty() {
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await
    }
}

/// An event whose records are being written to the queue (its text first).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Emit {
    None,
    /// The event's text from this offset on, then the event.
    Event(usize),
}

/// The receive side of a call (see the module).
pub struct Downlink<'h> {
    ws: FrameDecoder,
    parser: EventParser<'h>,
    pcm: Pcm,
    q: Arc<Queue>,
    /// Bytes of the current WebSocket data piece at the front of the next input.
    payload_left: usize,
    skip: bool,
    emit: Emit,
    /// A protocol error: the rest of the stream is not parsed.
    broken: bool,
}

/// base64 → PCM → playout, and which response's audio is dropped.
struct Pcm {
    b64: b64::Decoder,
    le: LeDecoder,
    rs: Option<Resampler>,
    event_samples: usize,
    last_audio: Option<Instant>,
    /// Responses begun (`response.created`); the current one is active until its end.
    seq: u32,
    active: bool,
    /// The audio of the current response is dropped (the session cut it off).
    dropping: bool,
}

impl<'h> Downlink<'h> {
    /// [`Downlink::new`] in a box, built in this function's frame (not in the session's
    /// construction, which an embedder's call future holds for the whole call).
    #[inline(never)]
    pub(crate) fn boxed(hold: &'h mut [u8], rs: Option<Resampler>, q: Arc<Queue>) -> Box<Self> {
        Box::new(Self::new(hold, rs, q))
    }

    pub(crate) fn new(hold: &'h mut [u8], rs: Option<Resampler>, q: Arc<Queue>) -> Self {
        Self {
            ws: FrameDecoder::new(),
            parser: EventParser::new(hold),
            pcm: Pcm {
                b64: b64::Decoder::new(),
                le: LeDecoder::new(),
                rs,
                event_samples: 0,
                last_audio: None,
                seq: 0,
                active: false,
                dropping: false,
            },
            q,
            payload_left: 0,
            skip: false,
            emit: Emit::None,
            broken: false,
        }
    }

    /// Writes what is due of the event being emitted; `false` if the queue is full.
    fn flush_emit(&mut self, sink: &dyn PlayoutSink) -> bool {
        let Emit::Event(mut off) = self.emit else {
            return true;
        };
        let e = self.parser.last_event();
        let text = e.text.as_bytes();
        while off < text.len() {
            let n = (text.len() - off).min(TEXT_CHUNK);
            if !self.q.push(tag::TEXT, &[&text[off..off + n]]) {
                self.emit = Emit::Event(off);
                return false;
            }
            off += n;
        }
        let samples = if e.kind == EventKind::AudioDelta {
            self.pcm.event_samples as u32
        } else {
            0
        };
        let (played, queued) = (sink.played(), sink.queued() as u64);
        let flags = u8::from(e.stray_audio)
            | u8::from(!e.text.is_empty()) << 1
            | u8::from(e.text_truncated) << 2;
        let s = |v: &'_ str| -> ([u8; 1], usize) { ([v.len().min(64) as u8], v.len().min(64)) };
        let (l1, n1) = s(e.item_id);
        let (l2, n2) = s(e.response_id);
        let (l3, n3) = s(e.id);
        let (l4, n4) = s(e.code);
        let (l5, n5) = s(e.name);
        let head = {
            let mut h = [0u8; HEAD];
            h[0] = e.kind as u8;
            h[1] = flags;
            h[2..6].copy_from_slice(&samples.to_le_bytes());
            h[6..14].copy_from_slice(&played.to_le_bytes());
            h[14..22].copy_from_slice(&queued.to_le_bytes());
            h[22..26].copy_from_slice(&e.ms.unwrap_or(u32::MAX).to_le_bytes());
            h[26] = e.content_index;
            h
        };
        if !self.q.push(
            tag::EVENT,
            &[
                &head,
                &l1,
                &e.item_id.as_bytes()[..n1],
                &l2,
                &e.response_id.as_bytes()[..n2],
                &l3,
                &e.id.as_bytes()[..n3],
                &l4,
                &e.code.as_bytes()[..n4],
                &l5,
                &e.name.as_bytes()[..n5],
            ],
        ) {
            self.emit = Emit::Event(off);
            return false;
        }
        self.emit = Emit::None;
        if e.kind == EventKind::AudioDelta {
            self.pcm.event_samples = 0;
            self.pcm.last_audio = None;
        }
        true
    }
}

/// The fixed part of an event record: kind, flags, samples, the playout's played and queued
/// samples, `audio_start_ms`/`audio_end_ms` (`u32::MAX`: none), `content_index`.
pub(crate) const HEAD: usize = 27;

impl Pcm {
    /// How many base64 characters of audio the playout can take now.
    fn audio_budget(&mut self, q: &Queue, sink: &dyn PlayoutSink) -> usize {
        if self.active && !self.dropping && q.cut.load(Ordering::Acquire) == self.seq {
            self.dropping = true;
        }
        if self.dropping {
            return usize::MAX / 2;
        }
        // 4 characters make 3 bytes = 1.5 samples; leave slack for the codec carries.
        let budget = sink.free().saturating_sub(16) * 8 / 3;
        if budget < 64 {
            0
        } else {
            budget
        }
    }

    /// An event is complete: what the downlink itself does about it.
    fn on_event(&mut self, kind: EventKind) {
        match kind {
            EventKind::ResponseCreated => {
                self.seq = self.seq.wrapping_add(1);
                self.active = true;
                self.dropping = false;
            }
            EventKind::ResponseDone => {
                self.active = false;
                self.dropping = false;
            }
            EventKind::AudioDelta => {
                let _ = self.b64.finish();
                self.le.reset();
            }
            _ => {}
        }
    }

    /// Decodes base64 audio into the playout (unless its response was cut off).
    fn audio(&mut self, chars: &[u8], q: &Queue, sink: &mut dyn PlayoutSink) {
        let mut bytes = [0u8; 192];
        let mut pcm = [0i16; 100];
        let mut out = [0i16; 256];
        let mut rest = chars;
        while !rest.is_empty() {
            let (used, n) = match self.b64.decode(rest, &mut bytes) {
                Ok(v) => v,
                Err(_) => {
                    log::warn!("voice call: audio delta is not base64");
                    self.b64.reset();
                    self.le.reset();
                    return;
                }
            };
            if used == 0 && n == 0 {
                break;
            }
            rest = &rest[used..];
            let (_, samples) = self.le.decode(&bytes[..n], &mut pcm);
            let block = match self.rs.as_mut() {
                None => &pcm[..samples],
                Some(rs) => {
                    let (_, produced) = rs.process(&pcm[..samples], &mut out);
                    &out[..produced]
                }
            };
            // (the cut and the push in one critical section with the session's flush: audio
            // is either flushed with the rest or never queued)
            let (seq, active) = (self.seq, self.active);
            let pushed = critical_section::with(|_| {
                if active && q.cut.load(Ordering::Acquire) == seq {
                    return None;
                }
                // The budget given to the parser guarantees room; clamp all the same.
                let take = block.len().min(sink.free());
                sink.push(&block[..take]);
                Some(take)
            });
            match pushed {
                None => {
                    self.dropping = true;
                    return;
                }
                Some(n) => self.event_samples += n,
            }
        }
        let due = self
            .last_audio
            .is_none_or(|t| t.elapsed().as_micros() >= AUDIO_EVERY_US);
        if due && self.event_samples > 0 {
            let n = (self.event_samples as u32).to_le_bytes();
            if q.push(tag::AUDIO, &[&n]) {
                self.last_audio = Some(Instant::now());
            }
        }
    }
}

impl Downlink<'_> {
    /// Takes plaintext of the stream (changed in place where convenient), bot audio into
    /// `sink`. Returns how much was taken; the rest is to be offered again (the playout or the
    /// queue is full).
    pub fn feed(&mut self, data: &mut [u8], sink: &mut dyn PlayoutSink) -> usize {
        if self.broken {
            return data.len();
        }
        let mut pos = 0;
        let taken = loop {
            if !self.flush_emit(sink) {
                break pos;
            }
            if self.payload_left > 0 || (self.parser.has_pending() && !self.skip) {
                if self.skip {
                    pos += self.payload_left;
                    self.payload_left = 0;
                    continue;
                }
                if self.q.room() < ROOM {
                    break pos;
                }
                let budget = self.pcm.audio_budget(&self.q, sink);
                let chunk = &data[pos..pos + self.payload_left];
                let Self { parser, pcm, q, .. } = self;
                let (used, item) = match parser.feed(chunk, budget) {
                    Ok(v) => v,
                    Err(e) => {
                        log::warn!("voice call: malformed event ({e}); skipped");
                        parser.reset();
                        self.skip = true;
                        continue;
                    }
                };
                let mut blocked = false;
                match item {
                    Item::None => {}
                    Item::Blocked => blocked = true,
                    Item::Audio(chars) => {
                        if !pcm.dropping {
                            pcm.audio(chars, q, sink);
                        }
                    }
                    Item::BotText(piece) => {
                        if !pcm.dropping {
                            let n = piece.len().min(RECORD_MAX);
                            let _ = q.push(tag::CAPTION, &[&piece[..n]]);
                        }
                    }
                    Item::Event(e) => {
                        pcm.on_event(e.kind);
                        self.emit = Emit::Event(0);
                    }
                }
                pos += used;
                self.payload_left -= used;
                if blocked {
                    break pos;
                }
                continue;
            }
            if pos == data.len() {
                break pos;
            }
            // (room for what a frame header can bring: a ping, the close frame)
            if self.q.room() < ROOM {
                break pos;
            }
            let (n, item) = match self.ws.feed(&data[pos..]) {
                Ok(v) => v,
                Err(e) => {
                    log::warn!("voice call: {e}");
                    let _ = self.q.push(tag::WS_ERROR, &[]);
                    // (nothing more of this stream makes sense)
                    self.broken = true;
                    break data.len();
                }
            };
            match item {
                WsItem::NeedMore => pos += n,
                WsItem::Data { text, data: d } => {
                    let len = d.len();
                    // keep the payload in place; drop the frame header
                    pos += n - len;
                    self.payload_left = len;
                    if !text {
                        self.skip = true;
                    }
                }
                WsItem::MessageEnd { text } => {
                    pos += n;
                    if text && !self.skip {
                        if let Err(e) = self.parser.end_of_message() {
                            log::warn!("voice call: incomplete event ({e})");
                        }
                    } else {
                        self.parser.reset();
                    }
                    self.skip = false;
                }
                WsItem::Ping(p) => {
                    let _ = self.q.push(tag::PING, &[p]);
                    pos += n;
                }
                WsItem::Pong(_) => pos += n,
                WsItem::Close { code, reason } => {
                    let r = reason.len().min(123);
                    let _ = self
                        .q
                        .push(tag::CLOSE, &[&code.to_le_bytes(), &reason[..r]]);
                    pos += n;
                }
            }
        };
        let fed = self.q.fed.load(Ordering::Relaxed);
        self.q
            .fed
            .store(fed.wrapping_add(taken as u32), Ordering::Relaxed);
        taken
    }

    /// Bytes of the stream it can take soon: as many as the playout's room holds in base64
    /// characters (a lower bound: events carry more than their audio), or without limit while
    /// the audio is dropped.
    pub fn room(&mut self, sink: &dyn PlayoutSink) -> usize {
        let p = &mut self.pcm;
        if p.active && !p.dropping && self.q.cut.load(Ordering::Acquire) == p.seq {
            p.dropping = true;
        }
        if p.dropping {
            return usize::MAX;
        }
        sink.free() * 8 / 3
    }

    /// The stream has ended (`failed`: with an error). The session sees it once it has dealt
    /// with everything queued before.
    pub fn end(&mut self, failed: bool) {
        self.q.ended.store(1 + u8::from(failed), Ordering::Release);
        self.q.wake();
    }
}

/// A downlink and its own handle on the playout: what a platform runs where the data arrives
/// ([`crate::net::RxOffload`]).
pub struct OffloadJob<'h, P> {
    pub(crate) down: Downlink<'h>,
    pub(crate) sink: P,
}

impl<P: PlayoutSink> PlainRx for OffloadJob<'_, P> {
    fn feed(&mut self, data: &mut [u8]) -> usize {
        self.down.feed(data, &mut self.sink)
    }

    fn end(&mut self, failed: bool) {
        self.down.end(failed)
    }

    fn room(&mut self) -> usize {
        self.down.room(&self.sink)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;
    use alloc::vec;
    use alloc::vec::Vec;

    fn frame(out: &mut Vec<u8>, op: u8, payload: &[u8]) {
        out.push(0x80 | op);
        match payload.len() {
            n if n < 126 => out.push(n as u8),
            n if n < 65536 => {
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

    /// A server's stream: events, audio (also split into continuation frames), a long
    /// transcript, a ping, a close frame.
    fn script() -> (Vec<u8>, Vec<i16>) {
        let pcm: Vec<i16> = (0..9000).map(|i| ((i * 37) % 2000 - 1000) as i16).collect();
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        let b64 = grokpb::b64::encode(&bytes);
        let mut w = Vec::new();
        frame(
            &mut w,
            1,
            br#"{"type":"response.created","response":{"id":"r1"}}"#,
        );
        let half = b64.len() / 2 / 4 * 4;
        for part in [&b64[..half], &b64[half..]] {
            let ev = alloc::format!(
                r#"{{"type":"response.output_audio.delta","response_id":"r1","item_id":"i1","delta":"{part}"}}"#
            );
            // as two frames: a text frame without FIN, then a continuation
            let (a, b) = ev.as_bytes().split_at(ev.len() / 3);
            w.push(0x01);
            w.push(126);
            w.extend_from_slice(&(a.len() as u16).to_be_bytes());
            w.extend_from_slice(a);
            frame(&mut w, 0, b);
        }
        frame(&mut w, 9, b"ping!");
        let long: String = "word ".repeat(150);
        frame(
            &mut w,
            1,
            alloc::format!(r#"{{"type":"conversation.item.input_audio_transcription.completed","item_id":"u1","transcript":"{long}"}}"#)
                .as_bytes(),
        );
        frame(
            &mut w,
            1,
            br#"{"type":"response.output_audio_transcript.delta","delta":"Hello there"}"#,
        );
        frame(
            &mut w,
            1,
            br#"{"type":"response.done","response":{"id":"r1","status":"completed"}}"#,
        );
        frame(&mut w, 8, b"\x03\xe8bye");
        (w, pcm)
    }

    /// A playout that records what was pushed; `cap` samples fit until it is drained.
    struct Rec {
        cap: usize,
        queued: usize,
        pushed: Vec<i16>,
    }

    impl PlayoutSink for Rec {
        fn free(&self) -> usize {
            self.cap - self.queued
        }
        fn push(&mut self, s: &[i16]) {
            assert!(s.len() <= self.free());
            self.queued += s.len();
            self.pushed.extend_from_slice(s);
        }
        fn end_of_stream(&mut self) {}
        fn flush(&mut self) {
            self.queued = 0;
        }
        fn queued(&self) -> usize {
            self.queued
        }
        fn played(&self) -> u64 {
            0
        }
        fn is_idle(&self) -> bool {
            self.queued == 0
        }
    }

    /// What a session sees: (tag, payload) records, and the PCM that reached the playout.
    fn run(piece: &mut dyn FnMut() -> usize, playout_len: usize) -> (Vec<(u8, Vec<u8>)>, Vec<i16>) {
        let (mut wire, _) = script();
        let q = Arc::new(Queue::new(1024));
        let mut hold = vec![0u8; 1024];
        let mut down = Downlink::new(&mut hold, None, q.clone());
        let mut sink = Rec {
            cap: playout_len,
            queued: 0,
            pushed: Vec::new(),
        };
        let mut recs = Vec::new();
        let drain = |sink: &mut Rec, recs: &mut Vec<(u8, Vec<u8>)>| {
            let mut out = [0u8; RECORD_MAX];
            while let Some((t, len, next)) = q.peek(&mut out) {
                if t != tag::AUDIO {
                    recs.push((t, out[..len].to_vec()));
                }
                q.commit(next);
            }
            sink.queued = 0;
        };
        let mut at = 0;
        while at < wire.len() {
            let n = piece().clamp(1, wire.len() - at);
            let mut i = 0;
            let mut stuck = 0;
            while i < n {
                let took = down.feed(&mut wire[at + i..at + n], &mut sink);
                i += took;
                if took == 0 {
                    stuck += 1;
                    assert!(stuck < 3, "no progress with an empty playout and queue");
                    drain(&mut sink, &mut recs);
                } else {
                    stuck = 0;
                }
            }
            at += n;
        }
        drain(&mut sink, &mut recs);
        (recs, sink.pushed)
    }

    #[test]
    fn any_split_gives_the_same() {
        let (_, want_pcm) = script();
        let (want, pcm) = run(&mut || usize::MAX, 24_000);
        assert_eq!(pcm, want_pcm);
        let tags: Vec<u8> = want.iter().map(|r| r.0).collect();
        // created, delta, delta, ping, transcript (text in pieces), caption, delta event, done, close
        assert!(
            tags.starts_with(&[tag::EVENT, tag::EVENT, tag::EVENT, tag::PING]),
            "{tags:?}"
        );
        assert_eq!(*tags.last().unwrap(), tag::CLOSE);
        let text: Vec<u8> = want
            .iter()
            .filter(|r| r.0 == tag::TEXT)
            .flat_map(|r| r.1.clone())
            .collect();
        assert_eq!(text.len(), 750, "the long transcript, whole");
        assert!(want
            .iter()
            .any(|r| r.0 == tag::CAPTION && r.1 == b"Hello there"));
        for (name, mut piece, playout) in [
            (
                "1 byte",
                alloc::boxed::Box::new(|| 1usize) as alloc::boxed::Box<dyn FnMut() -> usize>,
                24_000,
            ),
            (
                "7 bytes, small playout",
                alloc::boxed::Box::new(|| 7usize),
                500,
            ),
            (
                "random, tiny playout",
                {
                    let mut x = 12345u32;
                    alloc::boxed::Box::new(move || {
                        x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                        1 + (x >> 16) as usize % 1500
                    })
                },
                200,
            ),
        ] {
            let (got, pcm) = run(&mut *piece, playout);
            assert_eq!(pcm, want_pcm, "{name}");
            // captions may come in more pieces; everything else is the same
            let norm = |r: &Vec<(u8, Vec<u8>)>| -> Vec<(u8, Vec<u8>)> {
                let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
                for (t, p) in r {
                    match out.last_mut() {
                        Some((lt, lp)) if *lt == *t && (*t == tag::CAPTION || *t == tag::TEXT) => {
                            lp.extend_from_slice(p)
                        }
                        _ => out.push((*t, p.clone())),
                    }
                }
                // (the playout's counters in the events differ with its size)
                for (t, p) in &mut out {
                    if *t == tag::EVENT {
                        p[6..22].fill(0);
                    }
                }
                out
            };
            assert_eq!(norm(&got), norm(&want), "{name}");
        }
    }

    /// The longest `send_task` request, in Russian, goes through the reader whole with a hold
    /// buffer of `CALL_HOLD`: as plain UTF-8 and with every character a `\uXXXX` (the worst
    /// case), the event's JSON with raw UTF-8 or ASCII only, fed in random pieces through the
    /// session's 2 kB queue. One byte more than the buffer is cut, and flagged. (The session
    /// would see the same: it copies the `TEXT` records into a buffer of the hold's size.)
    #[test]
    fn a_long_russian_task_fits_the_call_hold() {
        use crate::call::CALL_HOLD;
        use crate::harness::{task_request, TASK_REQUEST_MAX};
        use alloc::string::{String, ToString};

        let phrase = "Напиши \"отчёт\" о погоде\nв Москве \\ и ";
        let request: String = phrase.chars().cycle().take(TASK_REQUEST_MAX).collect();
        let request = request.trim().to_string();
        let plain = serde_json::to_string(&serde_json::json!({ "request": request })).unwrap();
        let mut escaped = String::from(r#"{"request":""#);
        for u in request.encode_utf16() {
            escaped.push_str(&alloc::format!("\\u{u:04x}"));
        }
        escaped.push_str(r#""}"#);
        assert!(escaped.len() > 11_900, "{}", escaped.len());
        let too_long = alloc::format!(r#"{{"request":"x{}"}}"#, "я".repeat((CALL_HOLD - 14) / 2));
        assert_eq!(too_long.len(), CALL_HOLD + 1);

        let mut x = 777u32;
        for (what, args, whole) in [
            ("plain", &plain, true),
            ("escaped", &escaped, true),
            ("too long", &too_long, false),
        ] {
            for ascii_only in [false, true] {
                let ev = serde_json::json!({
                    "type": "response.function_call_arguments.done",
                    "response_id": "resp_1", "item_id": "item_1", "call_id": "call_1",
                    "name": "send_task", "arguments": args,
                });
                let mut doc = serde_json::to_string(&ev).unwrap();
                if ascii_only {
                    let mut a = String::new();
                    for c in doc.chars() {
                        if c.is_ascii() {
                            a.push(c);
                        } else {
                            let mut u = [0u16; 2];
                            for u in c.encode_utf16(&mut u) {
                                a.push_str(&alloc::format!("\\u{u:04x}"));
                            }
                        }
                    }
                    doc = a;
                }
                // (and the end of the response, as the server sends it next: what is still to
                // be queued of the tool call goes when the stream moves on)
                let mut wire = Vec::new();
                frame(&mut wire, 1, doc.as_bytes());
                frame(
                    &mut wire,
                    1,
                    br#"{"type":"response.done","response":{"id":"resp_1","status":"completed"}}"#,
                );
                let q = Arc::new(Queue::new(2048));
                let mut hold = vec![0u8; CALL_HOLD];
                let mut down = Downlink::new(&mut hold, None, q.clone());
                let mut sink = Rec { cap: 4800, queued: 0, pushed: Vec::new() };
                let (mut text, mut flags) = (Vec::new(), None);
                let drain = |text: &mut Vec<u8>, flags: &mut Option<u8>| {
                    let mut out = [0u8; RECORD_MAX];
                    let mut n = 0;
                    while let Some((t, len, next)) = q.peek(&mut out) {
                        n += 1;
                        match t {
                            tag::TEXT => text.extend_from_slice(&out[..len]),
                            tag::EVENT if out[0] == EventKind::ToolCall as u8 => {
                                *flags = Some(out[1])
                            }
                            _ => {}
                        }
                        q.commit(next);
                    }
                    n
                };
                let mut at = 0;
                while at < wire.len() {
                    x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    let n = (1 + (x >> 16) as usize % 3000).min(wire.len() - at);
                    let took = down.feed(&mut wire[at..at + n], &mut sink);
                    at += took;
                    let drained = drain(&mut text, &mut flags);
                    assert!(took > 0 || drained > 0, "no progress");
                }
                drain(&mut text, &mut flags);
                let flags = flags.expect("the event");
                let text = core::str::from_utf8(&text).unwrap();
                let case = alloc::format!("{what}, ascii only {ascii_only}");
                if whole {
                    assert_eq!(flags & 4, 0, "{case}: not truncated");
                    assert_eq!(text, args.as_str(), "{case}");
                    assert_eq!(task_request(text).as_deref(), Ok(request.as_str()), "{case}");
                } else {
                    assert_ne!(flags & 4, 0, "{case}: truncated");
                    assert!(args.starts_with(text) && text.len() + 4 > CALL_HOLD, "{case}");
                }
            }
        }
    }

    /// A cut drops the rest of the response's audio, not the next response's.
    #[test]
    fn a_cut_drops_the_rest_of_its_response() {
        let (mut wire, want_pcm) = script();
        let q = Arc::new(Queue::new(4096));
        let mut hold = vec![0u8; 1024];
        let mut down = Downlink::new(&mut hold, None, q.clone());
        let mut sink = Rec {
            cap: 48_000,
            queued: 0,
            pushed: Vec::new(),
        };
        // the first frame (response.created) and a bit of the first delta
        let n = down.feed(&mut wire[..300], &mut sink);
        assert_eq!(n, 300);
        q.cut.store(1, Ordering::Release);
        let rest = down.feed(&mut wire[300..], &mut sink);
        assert_eq!(300 + rest, wire.len());
        assert!(
            sink.pushed.len() < want_pcm.len() / 10,
            "{} samples queued",
            sink.pushed.len()
        );
        assert!(!down.pcm.dropping, "response.done ends the cut");
    }
}
