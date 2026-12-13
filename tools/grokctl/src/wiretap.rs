//! What a call's connection looks like on the wire, and a reader that takes it at a set pace
//! (`grokctl live call --wire`, `--read-kbps`, `--rcvbuf`): sizes and timings only.
//!
//! * [`Tap`] sits between the TCP socket and TLS. It counts what arrives per 100 ms, reads
//!   the TLS record headers as they pass (sizes; the records themselves stay encrypted), and
//!   can hold the reading to a rate — a token bucket of 20 ms — to see whether the service
//!   delivers as fast as its reader takes, or at a pace of its own: the time in which the
//!   reader was allowed to read and the socket had nothing is counted ("starved").
//! * [`Frames`] reads the WebSocket frame headers of the decrypted stream: frame sizes, the
//!   messages they make, and the event name at the head of each message.
//!
//! Nothing of the payload is kept beyond the event's name.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// One slot per 100 ms since the connection's first received byte.
#[derive(Default, Clone, Copy)]
pub struct Slot {
    pub down: u32,
    pub up: u32,
    /// Milliseconds in which the reader wanted bytes, was allowed to take them, and the
    /// socket had none (counted in the slot in which the wait ended).
    pub starved_ms: u32,
    pub reads: u32,
}

#[derive(Default)]
pub struct WireStats {
    pub since: Option<Instant>,
    pub slots: Vec<Slot>,
    /// Sizes of the TLS records received (the 5-byte header not counted), by content type.
    pub records: Vec<(u32, u8, u16)>,
    rec_head: Vec<u8>,
    rec_left: usize,
    /// (ms since the first byte, opcode, fin, payload bytes) of every WebSocket frame.
    pub frames: Vec<(u32, u8, bool, u32)>,
    /// (ms, event name, bytes, frames) of every WebSocket text message.
    pub messages: Vec<(u32, String, u32, u32)>,
}

impl WireStats {
    fn slot(&mut self) -> &mut Slot {
        let since = *self.since.get_or_insert_with(Instant::now);
        let at = (since.elapsed().as_millis() / 100) as usize;
        if self.slots.len() <= at {
            self.slots.resize(at + 1, Slot::default());
        }
        &mut self.slots[at]
    }

    pub fn ms(&self) -> u32 {
        self.since.map_or(0, |s| s.elapsed().as_millis() as u32)
    }

    fn raw_down(&mut self, data: &[u8]) {
        let slot = self.slot();
        slot.down += data.len() as u32;
        slot.reads += 1;
        let ms = self.ms();
        let mut rest = data;
        while !rest.is_empty() {
            if self.rec_left > 0 {
                let n = self.rec_left.min(rest.len());
                self.rec_left -= n;
                rest = &rest[n..];
                continue;
            }
            let need = 5 - self.rec_head.len();
            let n = need.min(rest.len());
            self.rec_head.extend_from_slice(&rest[..n]);
            rest = &rest[n..];
            if self.rec_head.len() == 5 {
                let len = u16::from_be_bytes([self.rec_head[3], self.rec_head[4]]);
                self.records.push((ms, self.rec_head[0], len));
                self.rec_left = len as usize;
                self.rec_head.clear();
            }
        }
    }
}

/// The TCP socket of a voice connection, counted and (optionally) held to a reading rate.
pub struct Tap {
    tcp: TcpStream,
    stats: Rc<RefCell<WireStats>>,
    /// Bytes per second the reader may take; `None`: as fast as they come.
    rate: Option<u64>,
    tokens: f64,
    filled: Instant,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
    empty_since: Option<Instant>,
}

impl Tap {
    pub fn new(tcp: TcpStream, stats: Rc<RefCell<WireStats>>, read_kbps: Option<u32>) -> Self {
        Self {
            tcp,
            stats,
            rate: read_kbps.map(|k| u64::from(k) * 1000),
            tokens: 0.0,
            filled: Instant::now(),
            sleep: None,
            empty_since: None,
        }
    }
}

impl AsyncRead for Tap {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let me = &mut *self;
        let mut allowed = buf.remaining();
        if let Some(rate) = me.rate {
            // (20 ms of the rate at most in hand: no long bursts after a pause)
            let now = Instant::now();
            let cap = rate as f64 * 0.02;
            me.tokens =
                (me.tokens + now.duration_since(me.filled).as_secs_f64() * rate as f64).min(cap);
            me.filled = now;
            if me.tokens < 1024.0f64.min(cap) {
                let wait = Duration::from_secs_f64((cap / 2.0 - me.tokens).max(1.0) / rate as f64);
                let mut sleep = Box::pin(tokio::time::sleep(wait));
                // (registers the waker)
                if sleep.as_mut().poll(cx).is_pending() {
                    me.sleep = Some(sleep);
                    return Poll::Pending;
                }
            }
            me.sleep = None;
            allowed = allowed.min(me.tokens as usize).max(1);
        }
        let mut limited = buf.take(allowed);
        match Pin::new(&mut me.tcp).poll_read(cx, &mut limited) {
            Poll::Pending => {
                me.empty_since.get_or_insert_with(Instant::now);
                Poll::Pending
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) => {
                let n = limited.filled().len();
                // SAFETY: `limited` has initialised these `n` bytes of `buf`'s unfilled part.
                unsafe { buf.assume_init(n) };
                buf.advance(n);
                me.tokens -= n as f64;
                let mut stats = me.stats.borrow_mut();
                let filled = buf.filled();
                stats.raw_down(&filled[filled.len() - n..]);
                if let Some(since) = me.empty_since.take() {
                    stats.slot().starved_ms += since.elapsed().as_millis() as u32;
                }
                Poll::Ready(Ok(()))
            }
        }
    }
}

impl AsyncWrite for Tap {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let me = &mut *self;
        let done = Pin::new(&mut me.tcp).poll_write(cx, data);
        if let Poll::Ready(Ok(n)) = &done {
            let mut stats = me.stats.borrow_mut();
            if stats.since.is_some() {
                stats.slot().up += *n as u32;
            }
        }
        done
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

/// The WebSocket frames of the decrypted stream (server to client: no masks), after the
/// answer to the upgrade.
#[derive(Default)]
pub struct Frames {
    upgraded: bool,
    tail: [u8; 4],
    head: Vec<u8>,
    left: u64,
    /// The message being received: bytes, frames, the first bytes of its payload.
    message: (u32, u32, Vec<u8>),
    control: bool,
}

impl Frames {
    pub fn feed(&mut self, stats: &mut WireStats, data: &[u8]) {
        let ms = stats.ms();
        let mut rest = data;
        while !rest.is_empty() {
            if !self.upgraded {
                // (the end of the HTTP answer: an empty line)
                let b = rest[0];
                rest = &rest[1..];
                self.tail = [self.tail[1], self.tail[2], self.tail[3], b];
                self.upgraded = &self.tail == b"\r\n\r\n";
                continue;
            }
            if self.left > 0 {
                let n = (self.left.min(rest.len() as u64)) as usize;
                if !self.control && self.message.2.len() < 96 {
                    let keep = (96 - self.message.2.len()).min(n);
                    self.message.2.extend_from_slice(&rest[..keep]);
                }
                self.left -= n as u64;
                rest = &rest[n..];
                if self.left == 0 {
                    self.end_of_frame(stats, ms);
                }
                continue;
            }
            self.head.push(rest[0]);
            rest = &rest[1..];
            let need = match self.head.get(1).map(|b| b & 0x7f) {
                None => 2,
                Some(126) => 4,
                Some(127) => 10,
                Some(_) => 2,
            };
            if self.head.len() < need {
                continue;
            }
            let len = match need {
                4 => u64::from(u16::from_be_bytes([self.head[2], self.head[3]])),
                10 => u64::from_be_bytes(self.head[2..10].try_into().unwrap_or([0; 8])),
                _ => u64::from(self.head[1] & 0x7f),
            };
            let (fin, opcode) = (self.head[0] & 0x80 != 0, self.head[0] & 0x0f);
            stats.frames.push((ms, opcode, fin, len as u32));
            self.control = opcode >= 8;
            if !self.control {
                self.message.0 += len as u32;
                self.message.1 += 1;
            }
            self.left = len;
            if len == 0 {
                self.end_of_frame(stats, ms);
            }
        }
    }

    fn end_of_frame(&mut self, stats: &mut WireStats, ms: u32) {
        let fin = self.head.first().is_some_and(|b| b & 0x80 != 0);
        self.head.clear();
        if self.control || !fin {
            return;
        }
        let (bytes, frames, start) = std::mem::take(&mut self.message);
        const KEY: &[u8] = b"\"type\":\"";
        let name = start
            .windows(KEY.len())
            .position(|w| w == KEY)
            .map(|at| {
                start[at + KEY.len()..]
                    .iter()
                    .take_while(|b| b.is_ascii_lowercase() || matches!(b, b'.' | b'_'))
                    .map(|b| *b as char)
                    .collect::<String>()
            })
            .unwrap_or_else(|| "?".into());
        stats.messages.push((ms, name, bytes, frames));
    }
}

fn spread(sizes: &mut [u32]) -> String {
    if sizes.is_empty() {
        return "none".into();
    }
    sizes.sort_unstable();
    let at = |q: usize| sizes[(sizes.len() - 1) * q / 100];
    format!(
        "{} of {}..{} bytes (median {}, 10 % under {}, 90 % under {}; {} kB in all)",
        sizes.len(),
        sizes[0],
        sizes[sizes.len() - 1],
        at(50),
        at(10),
        at(90),
        sizes.iter().map(|s| u64::from(*s)).sum::<u64>() / 1000
    )
}

/// The report: lines of sizes and timings. `from_ms`: only what arrived from then on is
/// described in the sizes (the answer, not the call's set-up); the time line is whole.
pub fn report(stats: &WireStats, from_ms: u32) -> Vec<String> {
    let mut out = Vec::new();
    let mut records: Vec<u32> = stats
        .records
        .iter()
        .filter(|r| r.0 >= from_ms && r.1 == 23)
        .map(|r| u32::from(r.2))
        .collect();
    out.push(format!(
        "wire, from {from_ms} ms after the first byte: TLS records {}",
        spread(&mut records)
    ));
    let mut frames: Vec<u32> = stats
        .frames
        .iter()
        .filter(|f| f.0 >= from_ms)
        .map(|f| f.3)
        .collect();
    let unfinished = stats
        .frames
        .iter()
        .filter(|f| f.0 >= from_ms && !f.2)
        .count();
    out.push(format!(
        "wire: WebSocket frames {}; frames that are not the last of their message: {unfinished}",
        spread(&mut frames)
    ));
    let mut by_name: BTreeMap<&str, Vec<u32>> = BTreeMap::new();
    for (ms, name, bytes, _) in &stats.messages {
        if *ms >= from_ms {
            by_name.entry(name.as_str()).or_default().push(*bytes);
        }
    }
    for (name, sizes) in &mut by_name {
        out.push(format!("wire: event {name}: {}", spread(sizes)));
    }
    let line = |what: &str, pick: &dyn Fn(&Slot) -> u32, div: u32| {
        format!(
            "wire: {what} per 100 ms: {}",
            stats
                .slots
                .iter()
                .map(|s| (pick(s) / div).to_string())
                .collect::<Vec<_>>()
                .join(" ")
        )
    };
    out.push(line("received, kB", &|s| s.down, 1000));
    out.push(line("sent, kB", &|s| s.up, 1000));
    out.push(line(
        "the reader was free to read and the socket was empty, ms",
        &|s| s.starved_ms,
        1,
    ));
    out
}
