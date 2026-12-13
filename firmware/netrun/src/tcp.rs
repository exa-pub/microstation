//! The station's TCP connections: `crates/nettcp` on the radio.
//!
//! Every received frame passes `crate::ip`, which hands the TCP segments here ([`input`]).
//! Our TCP keeps no receive buffer: a segment in order stays in
//! the frame it came in (a descriptor of the radio's receive ring, or the radio's copy of the
//! frame in the internal heap) until the reader
//! takes its payload — copied ([`Socket::read`]) or as the frame itself, to be read or changed
//! in place ([`Socket::read_seg`]). The receive window is not the size of a buffer: a
//! constant for a near host, more for a far one ([`CONFIG`]). When a reader falls behind, its
//! frames pile up; past `park_hard` of them what arrives is copied to PSRAM ([`RxCopy`], the
//! connection's store) or, without room, dropped and sent again by the sender. Segments that
//! arrive ahead of a gap are copied too: they wait a round trip for the repair, and their frame
//! goes back to the radio at once. Only these exceptions are copied; the in-order path is not.
//! The design and the measurements: `docs/decisions/receive-window.md`, `docs/decisions/receive-window.md`.
//!
//! Frames go out through esp-radio's `sta_send` (the library copies them). The next hop's MAC
//! address comes from `crate::ip` (learnt from the ARP packets that pass, or asked for).
//!
//! All state is in one static behind a critical section, taken briefly and never across an
//! `await`; frames are dropped only outside it (freeing one takes a lock of the WiFi library).
//! [`timers`] runs the timers (the firmware's `tcp_task`). Everything here runs on the PRO
//! core; one connection at a time can hand its segments to the APP core's TLS reader as they
//! arrive ([`Socket::start_feed`], `crate::reader`).
use core::{
    cell::RefCell,
    future::poll_fn,
    net::Ipv4Addr,
    sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed},
    task::Poll,
};

use alloc::{boxed::Box, vec};
use critical_section::Mutex;
use embassy_futures::select::select3;
use embassy_sync::{
    blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal, waitqueue::WakerRegistration,
};
use embassy_time::{Duration, Instant, Timer};
use esp_radio::wifi::{self as radio, RxFrame};
use nettcp::{
    Armed, Config, Conn, Frame, IoError, State,
    wire::{self, Segment},
};

/// Connections open at a time.
pub const MAX_CONNS: usize = 6;
/// Send buffer of a connection (PSRAM, by its size): what can be on its way at a time. With
/// 8 kB and the backend 110–180 ms away a dictation was uploaded at 45–58 kB/s.
const TX_BUF: usize = 32 * 1024;

/// The receive side's settings for connections opened from now on. Chosen by measurement on a
/// board (`docs/decisions/receive-window.md`):
///
/// * window 24 kB for a near host: what a busy reader can leave in flight without losses —
///   the park, the radio's ring and the access point's hold together. 32 kB already lost
///   segments in the call imitation, 64 kB for every connection lost 145–153 per MB.
/// * beyond that, 1.2 MB/s of the shortest round trip (up to 128 kB): a host 110 ms away (the
///   backend) gets its bandwidth–delay product at that rate. With the store it reads the far
///   host at main's rate or faster; 600 kB/s (up to 96 kB) read it at
///   410–490 kB/s, 24 kB for everybody at 170. The call imitation's 8–10 % loss with 1.2 MB/s
///   was the sign-in's polls on the unsigned bench board — 265 ms of the
///   PRO core's executor each — not the window: measured without them, the call reads as fast
///   with either rate.
/// * 8 of the radio's frames per connection (parked and out of order together); what a reader
///   leaves beyond them, and every segment ahead of a gap, is copied to PSRAM (`store`, up to
///   80 copies: with the park's 16, more than the largest window in full segments) and its frame goes back to the radio at once. With the copies the whole window
///   can be held — our TCP drops nothing the sender has in flight — and a reader that falls
///   behind keeps few of the ring's descriptors. Measured over the own ring (docs/decisions/receive-window.md):
///   16 instead of 8 lost frames at the radio in the call imitation; 1–6 % of a download's
///   segments are copied (a reader behind), 14 % with a far download during a call.
/// * no hold of the radio for a reader that falls behind: the copies take what it leaves. Such
///   holds (removed) had cost the access point its rate and, when they ran out, ended in drops
///   (the call imitation's upload stalled 2.3 s); the radio is still held when its queue runs
///   short (`rxpace::HOLD_MARGIN`).
pub const CONFIG: Config = Config {
    window: 24 * 1024,
    window_rate: 1_200_000,
    window_max: 128 * 1024,
    park_hard: 8,
    store: 80,
    ..Config::DEFAULT
};

// What a connection can hold — the park (frames or copies) and the store — covers the largest
// window in full-size segments, and the copies of one connection fit the shared limit.
const _: () =
    assert!(CONFIG.window_max as usize <= (nettcp::PARK_CAP + CONFIG.store) * CONFIG.mss as usize);
const _: () = assert!(CONFIG.store + nettcp::PARK_CAP <= COPY_MAX);

/// A frame as our TCP sees it: the radio's, or a copy of a segment's payload.
pub enum Rx {
    Radio(RxFrame),
    Copy(RxCopy),
}

impl Frame for Rx {
    fn bytes(&self) -> &[u8] {
        match self {
            Rx::Radio(f) => f.as_slice(),
            Rx::Copy(c) => &c.0,
        }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        match self {
            Rx::Radio(f) => f.as_mut_slice(),
            Rx::Copy(c) => &mut c.0,
        }
    }

    fn is_copy(&self) -> bool {
        matches!(self, Rx::Copy(_))
    }
}

/// Copies alive at most, all connections together (each up to an MSS of PSRAM).
pub const COPY_MAX: usize = 128;
static COPIES: AtomicUsize = AtomicUsize::new(0);
/// The most copies alive at a time since boot, and copies not made for want of room.
pub static COPIES_PEAK: AtomicUsize = AtomicUsize::new(0);
pub static COPIES_REFUSED: AtomicU32 = AtomicU32::new(0);

/// A segment's payload copied out of the radio's frame into PSRAM (our TCP's store: a segment
/// ahead of a gap, or behind a full park). Made on the network core and dropped there or on
/// the APP core's reader's way back; at most [`COPY_MAX`] alive.
pub struct RxCopy(Box<[u8]>);

impl RxCopy {
    /// `None` when [`COPY_MAX`] copies are alive.
    fn of(data: &[u8]) -> Option<Self> {
        let n = COPIES.fetch_add(1, Relaxed);
        if n >= COPY_MAX {
            COPIES.fetch_sub(1, Relaxed);
            COPIES_REFUSED.fetch_add(1, Relaxed);
            return None;
        }
        COPIES_PEAK.fetch_max(n + 1, Relaxed);
        // (a full segment is above the allocator's line for internal RAM: PSRAM, PRO core's
        // half)
        Some(Self(Box::from(data)))
    }
}

impl Drop for RxCopy {
    fn drop(&mut self) {
        COPIES.fetch_sub(1, Relaxed);
    }
}

/// Copies alive now.
pub fn copies() -> usize {
    COPIES.load(Relaxed)
}

/// The payload of a received segment, in the radio's frame (zero copy). Read or change it in
/// place; dropping it gives the frame back. (Production does not use it yet: it is for the TLS
/// reader that decrypts in place; the bring-up build's `nget raw` reads through it.)
pub struct RxSeg(nettcp::Seg<Rx>);

impl core::ops::Deref for RxSeg {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.0.data()
    }
}

impl core::ops::DerefMut for RxSeg {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.0.data_mut()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The peer reset the connection (or this side gave it up).
    Reset,
    /// The peer refused the connection.
    Refused,
    /// No answer from the peer in time.
    TimedOut,
    /// No address, no route, no answer to ARP.
    NoRoute,
    /// All connections are in use.
    NoSlot,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(self, f)
    }
}

impl core::error::Error for Error {}

impl embedded_io_async::Error for Error {
    fn kind(&self) -> embedded_io_async::ErrorKind {
        match self {
            Error::Reset => embedded_io_async::ErrorKind::ConnectionReset,
            Error::Refused => embedded_io_async::ErrorKind::ConnectionRefused,
            Error::TimedOut => embedded_io_async::ErrorKind::TimedOut,
            Error::NoRoute => embedded_io_async::ErrorKind::NotConnected,
            Error::NoSlot => embedded_io_async::ErrorKind::OutOfMemory,
        }
    }
}

fn io_err(e: IoError) -> Error {
    match e {
        IoError::Failed(nettcp::Error::Refused) => Error::Refused,
        IoError::Failed(nettcp::Error::TimedOut) => Error::TimedOut,
        _ => Error::Reset,
    }
}

struct Slot {
    conn: Conn<Rx>,
    epoch: u32,
    reader: WakerRegistration,
    writer: WakerRegistration,
    /// The next hop's MAC address.
    mac: [u8; 6],
    /// A [`Socket`] still refers to it.
    owned: bool,
    /// Its in-order segments go to the APP core's reader (`reader::FEED`) as they arrive.
    feed: bool,
}

/// Counters of the connections that have ended (live ones are added when read).
#[derive(Clone, Copy, Default, Debug)]
pub struct Totals {
    pub conns: u32,
    pub s: nettcp::Stats,
    /// TCP segments for no connection (answered with a reset).
    pub strays: u32,
    /// Frames of ours (ARP, DHCP, DNS, ping replies) that found no room to be sent.
    pub tx_lost: u32,
}

fn add(a: &mut nettcp::Stats, b: &nettcp::Stats) {
    a.segs_in += b.segs_in;
    a.bytes_in += b.bytes_in;
    a.dup_in += b.dup_in;
    a.ooo_dropped += b.ooo_dropped;
    a.ooo_kept += b.ooo_kept;
    a.overflow_dropped += b.overflow_dropped;
    a.copied += b.copied;
    a.spilled += b.spilled;
    a.segs_out += b.segs_out;
    a.acks_out += b.acks_out;
    a.retransmits += b.retransmits;
    a.rtos += b.rtos;
    a.fast_retransmits += b.fast_retransmits;
}

struct Tcp {
    slots: [Option<Slot>; MAX_CONNS],
    epoch: u32,
    ip_id: u16,
    rr: usize,
    ip: [u8; 4],
    mac: [u8; 6],
    cfg: Config,
    /// A reset to send for a segment that belongs to no connection: (header, MAC).
    stray: Option<(wire::Header, [u8; 6])>,
    totals: Totals,
    /// When [`timers`] sleeps until.
    armed: Armed,
}

static TCP: Mutex<RefCell<Tcp>> = Mutex::new(RefCell::new(Tcp {
    slots: [const { None }; MAX_CONNS],
    epoch: 0,
    ip_id: 0,
    rr: 0,
    ip: [0; 4],
    mac: [0; 6],
    cfg: CONFIG,
    stray: None,
    armed: Armed::new(),
    totals: Totals {
        conns: 0,
        s: nettcp::Stats {
            segs_in: 0,
            bytes_in: 0,
            dup_in: 0,
            ooo_kept: 0,
            ooo_dropped: 0,
            overflow_dropped: 0,
            copied: 0,
            spilled: 0,
            segs_out: 0,
            acks_out: 0,
            retransmits: 0,
            rtos: 0,
            fast_retransmits: 0,
        },
        strays: 0,
        tx_lost: 0,
    },
}));

/// Something for [`task`] to look at (a timer may have moved, the link has room again).
static SIGNAL: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// The radio's send queue was full when there was something to send.
static TX_BLOCKED: AtomicBool = AtomicBool::new(false);
pub(crate) static TX_LOST: AtomicU32 = AtomicU32::new(0);

fn with<R>(f: impl FnOnce(&mut Tcp) -> R) -> R {
    critical_section::with(|cs| f(&mut TCP.borrow_ref_mut(cs)))
}

fn now_ms() -> u64 {
    Instant::now().as_millis()
}

/// The radio's frames to drop once the lock is released.
type Freed = heapless::Vec<RxFrame, 40>;

fn push(freed: &mut Freed) -> impl FnMut(Rx) + '_ {
    |f| match f {
        Rx::Radio(f) => {
            if let Err(f) = freed.push(f) {
                // (cannot happen: at most `park_hard` frames of a connection and one per call)
                // — leaked rather than freed under the lock
                core::mem::forget(f);
            }
        }
        // (a copy is the heap's: freed at once)
        Rx::Copy(c) => drop(c),
    }
}

impl Tcp {
    fn find(&mut self, seg: &Segment) -> Option<&mut Slot> {
        self.slots.iter_mut().flatten().find(|s| {
            s.conn.local == (seg.dst, seg.dst_port) && s.conn.remote == (seg.src, seg.src_port)
        })
    }

    fn slot(&mut self, idx: usize, epoch: u32) -> Option<&mut Slot> {
        self.slots[idx].as_mut().filter(|s| s.epoch == epoch)
    }

    /// The next frame to send (Ethernet), written into `buf`.
    fn next_frame(&mut self, now: u64, buf: &mut [u8], freed: &mut Freed) -> Option<usize> {
        if let Some((h, mac)) = self.stray.take() {
            wire::write_eth(buf, mac, self.mac, wire::ETHERTYPE_IPV4);
            self.ip_id = self.ip_id.wrapping_add(1);
            return Some(wire::ETH_HDR + h.write(&mut buf[wire::ETH_HDR..], 0, self.ip_id));
        }
        for k in 0..MAX_CONNS {
            let i = (self.rr + k) % MAX_CONNS;
            let our_mac = self.mac;
            self.ip_id = self.ip_id.wrapping_add(1);
            let ip_id = self.ip_id;
            let Some(s) = self.slots[i].as_mut() else {
                continue;
            };
            let before = (s.conn.state(), s.conn.error());
            let n = s.conn.poll_output(now, &mut buf[wire::ETH_HDR..], ip_id);
            if (s.conn.state(), s.conn.error()) != before {
                s.reader.wake();
                s.writer.wake();
                if s.conn.state() == State::Closed {
                    s.conn.drain(&mut push(freed));
                }
            }
            if let Some(n) = n {
                wire::write_eth(buf, s.mac, our_mac, wire::ETHERTYPE_IPV4);
                self.rr = i + 1;
                return Some(wire::ETH_HDR + n);
            }
        }
        None
    }

    /// A slot nobody refers to any more and that has nothing left to do.
    /// The connections' earliest timer.
    fn earliest(&self) -> Option<u64> {
        self.slots
            .iter()
            .flatten()
            .filter_map(|s| s.conn.poll_at())
            .min()
    }

    fn take_dead(&mut self) -> Option<Slot> {
        let i = self.slots.iter().position(|s| {
            s.as_ref().is_some_and(|s| {
                !s.owned && (s.conn.finished() || s.conn.state() == State::TimeWait)
            })
        })?;
        let s = self.slots[i].take()?;
        self.totals.conns += 1;
        add(&mut self.totals.s, &s.conn.stats);
        Some(s)
    }
}

/// Wakes the timer task (`timers`), from any core: the APP core's reader has taken segments
/// (or has more room), or something is to be sent.
pub fn kick() {
    SIGNAL.signal(());
}

/// The offloaded connection's segments: what is parked goes to the APP core's reader (as far as
/// its queue takes it), and the window follows the reader's room. PRO core.
pub fn pump_feed() {
    use crate::reader::FEED;
    if !FEED.busy.load(Relaxed) {
        return;
    }
    let now = now_ms();
    let mut freed = Freed::new();
    let mut gave = false;
    with(|t| {
        let Some(s) = t.slots.iter_mut().flatten().find(|s| s.feed) else {
            return;
        };
        // what the reader's job can take, less what is on its way to it already: the window
        // is no more than that
        let room = FEED.room.load(Relaxed);
        let room = room.saturating_sub((crate::reader::TO_READER * 1460) as u32);
        s.conn.set_window(room, now);
        #[cfg(feature = "stats")]
        crate::reader::STATS
            .park_max
            .fetch_max(s.conn.parked() as u32, Relaxed);
        let mut free = push(&mut freed);
        while !FEED.to_reader.is_full() {
            match s.conn.recv_seg(now, &mut free) {
                Ok(Some(seg)) => {
                    #[cfg(feature = "stats")]
                    if FEED.to_reader.is_empty() {
                        FEED.filled_at.store(crate::reader::now_us(), Relaxed);
                    }
                    if let Err(RxSeg(seg)) = FEED.to_reader.push(RxSeg(seg)) {
                        // (cannot happen: one producer, room checked)
                        free(seg.frame);
                    }
                    gave = true;
                }
                Ok(None) => {
                    FEED.end.store(1, Relaxed);
                    gave = true;
                    break;
                }
                Err(IoError::WouldBlock) => break,
                Err(_) => {
                    FEED.end.store(2, Relaxed);
                    gave = true;
                    break;
                }
            }
        }
    });
    drop(freed);
    if gave {
        crate::reader::WAKE.wake();
    }
}

/// The frame [`flush`] writes into. A buffer on `flush`'s stack was cleared (1.5 kB) at every
/// call, also when nothing was due — after every batch from the radio, every read and every
/// write (audit S3). `flush` runs on the PRO core only; the flag keeps a second user out all
/// the same (it would get a buffer of its own).
struct TxScratch {
    buf: core::cell::UnsafeCell<[u8; 1536]>,
    busy: AtomicBool,
}

// SAFETY: `busy` gives the buffer to one user at a time
unsafe impl Sync for TxScratch {}

static TX_SCRATCH: TxScratch = TxScratch {
    buf: core::cell::UnsafeCell::new([0; 1536]),
    busy: AtomicBool::new(false),
};

/// Send what is due, as long as the radio takes frames.
pub fn flush() {
    if TX_SCRATCH
        .busy
        .swap(true, core::sync::atomic::Ordering::Acquire)
    {
        flush_own();
        return;
    }
    // SAFETY: ours until `busy` is cleared
    flush_with(unsafe { &mut *TX_SCRATCH.buf.get() });
    TX_SCRATCH
        .busy
        .store(false, core::sync::atomic::Ordering::Release);
}

#[inline(never)]
fn flush_own() {
    flush_with(&mut [0u8; 1536]);
}

fn flush_with(buf: &mut [u8; 1536]) {
    let now = now_ms();
    loop {
        if !radio::sta_can_send() {
            if !TX_BLOCKED.swap(true, Relaxed) {
                SIGNAL.signal(());
            }
            break;
        }
        let mut freed = Freed::new();
        let n = with(|t| t.next_frame(now, buf, &mut freed));
        drop(freed);
        match n {
            Some(n) => {
                if !radio::sta_send(&mut buf[..n]) {
                    // (sta_can_send said yes: only the link going down gets here)
                    TX_LOST.fetch_add(1, Relaxed);
                }
            }
            None => break,
        }
    }
    // (connections that have ended are forgotten; in the same pass:) what was just done may
    // have made a timer due before the one [`timers`] sleeps until (a delayed ACK, an RTO): it
    // wakes and sleeps less
    loop {
        let (dead, wake) = with(|t| match t.take_dead() {
            Some(d) => (Some(d), false),
            None => (None, t.armed.wake_for(t.earliest())),
        });
        match dead {
            Some(d) => drop(d),
            None => {
                if wake {
                    SIGNAL.signal(());
                }
                break;
            }
        }
    }
}

/// Segments of a batch from the radio after which the APP core's reader is fed (`pump_feed`)
/// before the rest of the batch is taken: in order, a connection holds at most `park_hard` of
/// the radio's frames before it copies to PSRAM, and a batch can bring more than that while
/// the reader is idle (audit S2). 0: only at the batch's end. Bring-up: `feedevery N`.
pub static FEED_EVERY: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(4);

/// A received TCP segment.
pub(crate) fn input(seg: Segment, frame: RxFrame) {
    let now = now_ms();
    let mut freed = Freed::new();
    let mut frame = Some(frame);
    // (the exception: the connection keeps it as a copy; the copy is made outside the lock)
    let copy = with(|t| deliver(t, &seg, &mut frame, now, &mut freed));
    drop(freed);
    if copy {
        let f = frame.take().unwrap();
        let (rx, seg) = match RxCopy::of(&f.as_slice()[seg.start..seg.end]) {
            Some(c) => {
                drop(f);
                let mut seg = seg;
                seg.end -= seg.start;
                seg.start = 0;
                (Rx::Copy(c), seg)
            }
            None => (Rx::Radio(f), seg),
        };
        let mut freed = Freed::new();
        with(|t| {
            if let Some(s) = t.find(&seg) {
                let w = s.conn.input(&seg, rx, now, &mut push(&mut freed));
                wake(s, w, &mut freed);
            }
        });
        drop(freed);
    }
}

fn wake(s: &mut Slot, w: nettcp::Wake, freed: &mut Freed) {
    if w.readable {
        s.reader.wake();
    }
    if w.writable {
        s.writer.wake();
    }
    if s.conn.state() == State::Closed {
        s.conn.drain(&mut push(freed));
    }
}

/// A segment to its connection, under the lock; `true` (the frame not taken) if the
/// connection wants it as a copy.
fn deliver(
    t: &mut Tcp,
    seg: &Segment,
    frame: &mut Option<RxFrame>,
    now: u64,
    freed: &mut Freed,
) -> bool {
    if let Some(s) = t.find(seg) {
        if s.conn.wants_copy(seg) {
            return true;
        }
        let w = s
            .conn
            .input(seg, Rx::Radio(frame.take().unwrap()), now, &mut push(freed));
        wake(s, w, freed);
        return false;
    }
    // for no connection of ours: a reset, unless it is one (RFC 9293 3.10.7.1)
    if seg.dst == t.ip && t.ip != [0; 4] && !seg.has(wire::RST) {
        t.totals.strays += 1;
        let mut mac = [0; 6];
        mac.copy_from_slice(&frame.as_ref().unwrap().as_slice()[6..12]);
        let (seq, ack, flags) = if seg.has(wire::ACK) {
            (seg.ack, 0, wire::RST)
        } else {
            (
                0,
                seg.seq.wrapping_add(seg.seq_len()),
                wire::RST | wire::ACK,
            )
        };
        t.stray = Some((
            wire::Header {
                src: seg.dst,
                dst: seg.src,
                src_port: seg.dst_port,
                dst_port: seg.src_port,
                seq,
                ack,
                flags,
                window: 0,
                syn_opts: None,
                sack: [(0, 0); 3],
                n_sack: 0,
            },
            mac,
        ));
    }
    let _ = freed.push(frame.take().unwrap());
    false
}

/// Our MAC address (the source of every frame).
pub(crate) fn set_mac(mac: [u8; 6]) {
    with(|t| t.mac = mac);
}

// ---------------------------------------------------------------------------------------------
// timers

/// Runs our TCP's timers (retransmissions, delayed ACKs, probes) and sends what waited for
/// room in the radio's send queue, for good. PRO core, the network's executor.
pub async fn timers() -> ! {
    let mut checked = Instant::now();
    loop {
        // (read and armed in one critical section: a change after it wakes the task, `flush`)
        let deadline = with(|t| {
            let later = now_ms() + 1000;
            // while the radio has no room, its room is waited for, not an overdue timer
            let at = match t.earliest() {
                Some(at) if !TX_BLOCKED.load(Relaxed) => at.min(later),
                _ => later,
            };
            t.armed.arm(at);
            Instant::from_millis(at)
        });
        let room = poll_fn(|cx| {
            if !TX_BLOCKED.load(Relaxed) {
                return Poll::Pending;
            }
            radio::sta_tx_register_waker(cx.waker());
            if radio::sta_can_send() {
                TX_BLOCKED.store(false, Relaxed);
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        });
        select3(Timer::at(deadline), SIGNAL.wait(), room).await;
        with(|t| t.armed.disarm());
        pump_feed();
        flush();
        // a connection whose address is gone (another network, a new lease) is dead
        if checked.elapsed() >= Duration::from_secs(1) {
            checked = Instant::now();
            let ip = crate::ip::config().map(|l| l.ip);
            let mut freed = Freed::new();
            with(|t| {
                for s in t.slots.iter_mut().flatten() {
                    if Some(s.conn.local.0) != ip && s.conn.state() != State::Closed {
                        s.conn.abort(&mut push(&mut freed));
                        // (no reset from an address that is not ours any more)
                        let _ = s.conn.poll_output(now_ms(), &mut [0u8; 64], 0);
                        s.reader.wake();
                        s.writer.wake();
                    }
                }
            });
            drop(freed);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// the connections

/// The receive side's settings for connections opened from now on (bring-up: `tcpcfg`).
pub fn set_config(cfg: Config) {
    with(|t| t.cfg = cfg);
}

pub fn config() -> Config {
    with(|t| t.cfg)
}

/// All connections' counters so far (the ended ones and the open ones).
pub fn totals() -> Totals {
    with(|t| {
        let mut tot = t.totals;
        for s in t.slots.iter().flatten() {
            add(&mut tot.s, &s.conn.stats);
        }
        tot.tx_lost = TX_LOST.load(Relaxed);
        tot
    })
}

/// Bring-up: every connection's receive and send state, one line.
pub fn snapshot() -> alloc::string::String {
    with(|t| {
        let mut out = alloc::string::String::new();
        let now = now_ms();
        for s in t.slots.iter().flatten() {
            let (nxt, cons, pend, edge, park, store, radio) = s.conn.recv_vars();
            let (cwnd, _, una, snxt, smax, swnd, rto) = s.conn.send_vars();
            let _ = core::fmt::write(
                &mut out,
                format_args!(
                    "[{:?} port {} unread {} park {} store {} radio {} offered {} past park_end {} W {} poll_at {:?}(now {}) snd cwnd {} wnd {} flight {} rto {}] ",
                    s.conn.state(),
                    s.conn.remote.1,
                    nxt.wrapping_sub(cons),
                    park,
                    store,
                    radio,
                    edge.wrapping_sub(nxt) as i32,
                    nxt.wrapping_sub(pend),
                    s.conn.window(),
                    s.conn.poll_at(),
                    now,
                    cwnd,
                    swnd,
                    smax.wrapping_sub(una),
                    rto
                ),
            );
            let _ = snxt;
        }
        out
    })
}

/// A TCP connection of ours.
pub struct Socket {
    idx: usize,
    epoch: u32,
}

impl Socket {
    /// Connect to `ip:port`. Waits until the connection is established or refused (the SYN
    /// is sent again with backing off); the caller bounds the time. `random`: two random
    /// numbers (the initial sequence number, the local port).
    pub async fn connect(ip: Ipv4Addr, port: u16, random: [u32; 2]) -> Result<Self, Error> {
        let dst = ip.octets();
        let (me, next) = crate::ip::route(dst).ok_or(Error::NoRoute)?;
        with(|t| t.ip = me);
        let mac = crate::ip::resolve(next).await.ok_or(Error::NoRoute)?;
        let iss = random[0];
        let sbuf = vec![0u8; TX_BUF].into_boxed_slice();
        let now = now_ms();
        let (idx, epoch) = with(|t| {
            let idx = t.slots.iter().position(Option::is_none)?;
            // an ephemeral port no connection of ours uses
            let port_ok = |p: u16, t: &Tcp| t.slots.iter().flatten().all(|s| s.conn.local.1 != p);
            let mut lport = 49152 + (random[1] % 16384) as u16;
            while !port_ok(lport, t) {
                lport = 49152 + (lport.wrapping_add(1) - 49152) % 16384;
            }
            t.epoch = t.epoch.wrapping_add(1);
            t.slots[idx] = Some(Slot {
                conn: Conn::connect(t.cfg, (me, lport), (dst, port), iss, sbuf, now),
                epoch: t.epoch,
                reader: WakerRegistration::new(),
                writer: WakerRegistration::new(),
                mac,
                owned: true,
                feed: false,
            });
            Some((idx, t.epoch))
        })
        .ok_or(Error::NoSlot)?;
        let sock = Socket { idx, epoch };
        flush();
        poll_fn(|cx| {
            with(|t| {
                let Some(s) = t.slot(idx, epoch) else {
                    return Poll::Ready(Err(Error::Reset));
                };
                match s.conn.state() {
                    State::SynSent => {
                        s.writer.register(cx.waker());
                        Poll::Pending
                    }
                    State::Closed => Poll::Ready(Err(match s.conn.error() {
                        Some(nettcp::Error::Refused) => Error::Refused,
                        Some(nettcp::Error::TimedOut) => Error::TimedOut,
                        _ => Error::Reset,
                    })),
                    _ => Poll::Ready(Ok(())),
                }
            })
        })
        .await?;
        Ok(sock)
    }

    pub fn local_port(&self) -> u16 {
        with(|t| t.slot(self.idx, self.epoch).map_or(0, |s| s.conn.local.1))
    }

    /// Bytes received and not read yet.
    pub fn recv_queue(&self) -> usize {
        with(|t| {
            t.slot(self.idx, self.epoch)
                .map_or(0, |s| s.conn.parked_bytes())
        })
    }

    /// The receive window announced (W).
    pub fn recv_capacity(&self) -> usize {
        with(|t| {
            t.slot(self.idx, self.epoch)
                .map_or(0, |s| s.conn.window() as usize)
        })
    }

    /// Read into `buf` (a copy out of the frames). `Ok(0)`: the peer has closed.
    pub async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        let (idx, epoch) = (self.idx, self.epoch);
        let r = poll_fn(|cx| {
            let mut freed = Freed::new();
            let r = with(|t| {
                let Some(s) = t.slot(idx, epoch) else {
                    return Poll::Ready(Err(Error::Reset));
                };
                match s.conn.recv(buf, now_ms(), &mut push(&mut freed)) {
                    Err(IoError::WouldBlock) => {
                        s.reader.register(cx.waker());
                        Poll::Pending
                    }
                    r => Poll::Ready(r.map_err(io_err)),
                }
            });
            drop(freed);
            r
        })
        .await;
        flush();
        r
    }

    /// The next received segment's payload, in its frame: no copy. `Ok(None)`: the peer has
    /// closed. (For the reader that decrypts in place; the frame counts against the radio's
    /// receive queue until it is dropped.)
    pub async fn read_seg(&mut self) -> Result<Option<RxSeg>, Error> {
        let (idx, epoch) = (self.idx, self.epoch);
        let r = poll_fn(|cx| {
            let mut freed = Freed::new();
            let r = with(|t| {
                let Some(s) = t.slot(idx, epoch) else {
                    return Poll::Ready(Err(Error::Reset));
                };
                match s.conn.recv_seg(now_ms(), &mut push(&mut freed)) {
                    Err(IoError::WouldBlock) => {
                        s.reader.register(cx.waker());
                        Poll::Pending
                    }
                    r => Poll::Ready(r.map(|s| s.map(RxSeg)).map_err(io_err)),
                }
            });
            drop(freed);
            r
        })
        .await;
        flush();
        r
    }

    /// From now on this connection's in-order segments go to the APP core's reader as they
    /// arrive (`reader::FEED`; one connection at a time). `false` if the feed is in use.
    pub fn start_feed(&mut self) -> bool {
        use crate::reader::FEED;
        if FEED.busy.swap(true, core::sync::atomic::Ordering::AcqRel) {
            return false;
        }
        FEED.end.store(0, Relaxed);
        FEED.room.store(u32::MAX, Relaxed);
        let ok = with(|t| {
            t.slot(self.idx, self.epoch)
                .map(|s| s.feed = true)
                .is_some()
        });
        if !ok {
            FEED.busy.store(false, Relaxed);
            return false;
        }
        pump_feed();
        flush();
        true
    }

    /// Ends the feed and drops what is in its queues. Only when the reader no longer runs a job
    /// for it (`reader::swap_job`).
    pub fn stop_feed(&mut self) {
        use crate::reader::FEED;
        let mine = with(|t| {
            t.slot(self.idx, self.epoch)
                .map(|s| {
                    // (the reader's room no longer limits the window)
                    s.conn.set_window(u32::MAX, now_ms());
                    core::mem::replace(&mut s.feed, false)
                })
                .unwrap_or(false)
        });
        if !mine {
            return;
        }
        while let Some(seg) = FEED.to_reader.pop() {
            drop(seg);
        }
        FEED.busy
            .store(false, core::sync::atomic::Ordering::Release);
        flush();
    }

    /// Queue data for sending (copied); waits for room.
    pub async fn write(&mut self, buf: &[u8]) -> Result<usize, Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        let (idx, epoch) = (self.idx, self.epoch);
        let r = poll_fn(|cx| {
            with(|t| {
                let Some(s) = t.slot(idx, epoch) else {
                    return Poll::Ready(Err(Error::Reset));
                };
                match s.conn.send(buf, now_ms()) {
                    Err(IoError::WouldBlock) => {
                        s.writer.register(cx.waker());
                        Poll::Pending
                    }
                    r => Poll::Ready(r.map_err(io_err)),
                }
            })
        })
        .await;
        flush();
        r
    }

    /// Close this side: a FIN follows what was written.
    pub fn close(&mut self) {
        with(|t| {
            if let Some(s) = t.slot(self.idx, self.epoch) {
                s.conn.close();
            }
        });
        flush();
    }

    /// Wait until everything written (and the FIN, after `close`) has been acknowledged, or
    /// the connection has ended.
    pub async fn flush(&mut self) -> Result<(), Error> {
        let (idx, epoch) = (self.idx, self.epoch);
        poll_fn(|cx| {
            with(|t| {
                let Some(s) = t.slot(idx, epoch) else {
                    return Poll::Ready(Ok(()));
                };
                if s.conn.all_acked() || s.conn.state() == State::Closed {
                    return Poll::Ready(match s.conn.error() {
                        Some(e) => Err(io_err(IoError::Failed(e))),
                        None => Ok(()),
                    });
                }
                s.writer.register(cx.waker());
                Poll::Pending
            })
        })
        .await
    }
}

impl Drop for Socket {
    /// Dropping a connection that is not closed aborts it (a reset goes out).
    fn drop(&mut self) {
        self.stop_feed();
        let mut freed = Freed::new();
        with(|t| {
            if let Some(s) = t.slot(self.idx, self.epoch) {
                s.owned = false;
                if !matches!(
                    s.conn.state(),
                    State::Closed | State::TimeWait | State::FinWait2
                ) {
                    s.conn.abort(&mut push(&mut freed));
                } else {
                    s.conn.drain(&mut push(&mut freed));
                    if s.conn.state() == State::FinWait2 {
                        // (the peer's FIN, if it comes, finds no connection: it gets a reset)
                        s.conn.abort(&mut push(&mut freed));
                        let _ = s.conn.poll_output(now_ms(), &mut [0u8; 64], 0);
                    }
                }
            }
        });
        drop(freed);
        flush();
    }
}

impl embedded_io_async::ErrorType for Socket {
    type Error = Error;
}

impl embedded_io_async::Read for Socket {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        Socket::read(self, buf).await
    }
}

impl embedded_io_async::Write for Socket {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Error> {
        Socket::write(self, buf).await
    }

    /// Hands the data to the stack and returns: no wait for the peer's acknowledgement (see
    /// `net.rs`, `Tcp`).
    async fn flush(&mut self) -> Result<(), Error> {
        Ok(())
    }
}
