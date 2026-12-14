//! The TLS reader of our own record layer (`crates/tlsrec`): a connection's records opened in
//! place, in the radio's frames, as the segments arrive — on the PRO core inside a `read`
//! ([`RxState`]), or, for a call, on the APP core as frames arrive ([`run`], [`Job`]).
//!
//! The hand-over between the cores ([`Feed`]): our TCP (PRO core) moves each in-order segment
//! of the offloaded connection into a single-producer/single-consumer queue of frame handles
//! as soon as it is parked (`tcp::pump_feed`); the APP core's reader decrypts it in place,
//! hands the plaintext to the job (WebSocket, JSON, base64 → playout, `grokvoice::downlink`) and
//! drops the frame there: esp-radio's `rx_release` (the one place every frame ends) gives a ring
//! frame's descriptors back to the MAC without a lock, from either core. (Sending the frames
//! back to the PRO core first was measured: slower, and it cost the call imitation's upload a
//! 2.3 s stall.) The queue, its indices and the lock below
//! are statics in internal RAM: the compare-and-set of the ESP32 is not atomic on PSRAM.
//!
//! [`Job`] is touched by the APP core only while it holds [`LOCK`], and installed and removed
//! by the PRO core only while it holds it: a removal waits at most for one step of the reader
//! (a few segments, well under a millisecond).
use core::{
    cell::UnsafeCell,
    future::poll_fn,
    mem::MaybeUninit,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, Ordering},
    task::Poll,
};

use embassy_sync::waitqueue::AtomicWaker;
#[cfg(feature = "stats")]
use embassy_time::Instant;
use embassy_time::{Duration, Timer};
use tlsrec::{Out, Reader};

use crate::tcp::RxSeg;

/// A queue between exactly one producer and one consumer (which may be on different cores).
pub struct Spsc<T, const N: usize> {
    slots: [UnsafeCell<MaybeUninit<T>>; N],
    head: AtomicU32,
    tail: AtomicU32,
}

// SAFETY: one producer and one consumer, each slot owned by exactly one side at a time (the
// indices are published with release and read with acquire)
unsafe impl<T: Send, const N: usize> Sync for Spsc<T, N> {}

impl<T, const N: usize> Spsc<T, N> {
    pub const fn new() -> Self {
        Self {
            slots: [const { UnsafeCell::new(MaybeUninit::uninit()) }; N],
            head: AtomicU32::new(0),
            tail: AtomicU32::new(0),
        }
    }

    pub fn len(&self) -> usize {
        self.tail
            .load(Ordering::Acquire)
            .wrapping_sub(self.head.load(Ordering::Acquire)) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn is_full(&self) -> bool {
        self.len() >= N
    }

    /// Producer side.
    pub fn push(&self, v: T) -> Result<(), T> {
        let tail = self.tail.load(Ordering::Relaxed);
        if tail.wrapping_sub(self.head.load(Ordering::Acquire)) as usize >= N {
            return Err(v);
        }
        // SAFETY: the slot is the producer's until `tail` is published
        unsafe { (*self.slots[tail as usize % N].get()).write(v) };
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Ok(())
    }

    /// Consumer side.
    pub fn pop(&self) -> Option<T> {
        let head = self.head.load(Ordering::Relaxed);
        if head == self.tail.load(Ordering::Acquire) {
            return None;
        }
        // SAFETY: published by the producer, the consumer's until `head` moves on
        let v = unsafe { (*self.slots[head as usize % N].get()).assume_init_read() };
        self.head.store(head.wrapping_add(1), Ordering::Release);
        Some(v)
    }
}

/// Segments given to the APP core at a time (the reader is normally done with each within a
/// millisecond; they count as read for the TCP window).
pub const TO_READER: usize = 4;

/// The hand-over of one connection's segments to the APP core.
pub struct Feed {
    /// In-order segments for the reader (producer: our TCP, PRO core).
    pub to_reader: Spsc<RxSeg, TO_READER>,
    /// The connection has nothing more: 1 the peer closed, 2 it failed.
    pub end: AtomicU8,
    /// A socket uses this feed.
    pub busy: AtomicBool,
    /// What the reader's job can take soon, bytes (the window follows it: `tcp::pump_feed`).
    pub room: AtomicU32,
    /// When the queue to the reader last went from empty to not empty (µs, wrapping; 0: it is
    /// empty or that was seen). Feature `stats`.
    #[cfg(feature = "stats")]
    pub filled_at: AtomicU32,
}

pub static FEED: Feed = Feed {
    to_reader: Spsc::new(),
    end: AtomicU8::new(0),
    busy: AtomicBool::new(false),
    room: AtomicU32::new(u32::MAX),
    #[cfg(feature = "stats")]
    filled_at: AtomicU32::new(0),
};

/// Wakes the APP core's reader (new segments, a job installed or removed).
pub static WAKE: AtomicWaker = AtomicWaker::new();

/// The installed job has ended (its last step saw the end): nothing to wake the reader for
/// until the job changes.
static JOB_ENDED: AtomicBool = AtomicBool::new(false);

/// Where the plaintext of an offloaded connection goes (the platform's adapter of a
/// `grokvoice::PlainRx`).
pub trait Plain {
    /// Takes plaintext (it may change it in place); fewer than offered: full for now.
    fn feed(&mut self, data: &mut [u8]) -> usize;
    fn end(&mut self, failed: bool);
    /// Bytes it can take soon (the TCP window offers no more).
    fn room(&mut self) -> usize;
}

/// What a step of the record layer left to be handed up.
#[derive(Clone, Copy)]
enum Pend {
    None,
    /// Held bytes (`lead`, `byte`), zeros, then the plaintext at `at..at + len` of the current
    /// segment.
    Data {
        lead: Option<u8>,
        byte: Option<u8>,
        zeros: usize,
        at: usize,
        len: usize,
    },
    /// A short record's data in the reader's buffer, from `off`.
    Small {
        off: usize,
        len: usize,
    },
}

/// What [`RxState::advance`] found.
pub enum Adv {
    /// Plaintext is waiting to be handed up ([`RxState::deliver`]).
    Ready,
    /// The next segment is needed ([`RxState::set_seg`]).
    NeedSeg,
    /// The current segment is done with: give its frame back.
    Done(RxSeg),
    /// The peer closed (close_notify).
    Closed,
}

/// The receive side of a connection of our own TLS: the record layer and where it stands in
/// the current segment.
pub struct RxState {
    pub rec: Reader,
    cur: Option<RxSeg>,
    pos: usize,
    pend: Pend,
}

impl RxState {
    pub fn new(rec: Reader) -> Self {
        Self {
            rec,
            cur: None,
            pos: 0,
            pend: Pend::None,
        }
    }

    /// A segment to read (only when [`Adv::NeedSeg`] was returned).
    pub fn set_seg(&mut self, seg: RxSeg) {
        self.cur = Some(seg);
        self.pos = 0;
    }

    /// Takes the next step over the current segment (decrypting in place).
    pub fn advance(&mut self) -> Result<Adv, tlsrec::Error> {
        if !matches!(self.pend, Pend::None) {
            return Ok(Adv::Ready);
        }
        let Some(seg) = self.cur.as_mut() else {
            return Ok(Adv::NeedSeg);
        };
        if self.pos == seg.len() {
            return Ok(Adv::Done(self.cur.take().expect("a segment")));
        }
        let at = self.pos;
        let (used, out) = self.rec.step(&mut seg[at..])?;
        self.pos += used;
        self.pend = match out {
            Out::None => Pend::None,
            Out::Data { pre, at: a, len } => Pend::Data {
                lead: pre.lead,
                byte: pre.byte,
                zeros: pre.zeros,
                at: at + a,
                len,
            },
            Out::Small(len) => Pend::Small { off: 0, len },
            // (the caller reads them from `rec.tickets()` before the next step, if it keeps them)
            Out::Tickets(_) => Pend::None,
            Out::Closed => return Ok(Adv::Closed),
        };
        Ok(Adv::Ready)
    }

    /// Hands up what is waiting, through `f` (which takes what it can of a slice and says how
    /// much). `true` when nothing is left.
    pub fn deliver(&mut self, f: &mut dyn FnMut(&mut [u8]) -> usize) -> bool {
        loop {
            match &mut self.pend {
                Pend::None => return true,
                Pend::Data {
                    lead,
                    byte,
                    zeros,
                    at,
                    len,
                } => {
                    for held in [lead, byte] {
                        if let Some(b) = *held {
                            let mut one = [b];
                            if f(&mut one) == 0 {
                                return false;
                            }
                            *held = None;
                        }
                    }
                    while *zeros > 0 {
                        let mut z = [0u8; 64];
                        let n = (*zeros).min(64);
                        let took = f(&mut z[..n]);
                        *zeros -= took;
                        if took == 0 {
                            return false;
                        }
                    }
                    while *len > 0 {
                        let seg = self.cur.as_mut().expect("the segment of the data");
                        let took = f(&mut seg[*at..*at + *len]);
                        *at += took;
                        *len -= took;
                        if took == 0 {
                            return false;
                        }
                    }
                    self.pend = Pend::None;
                }
                Pend::Small { off, len } => {
                    while *off < *len {
                        let took = f(&mut self.rec.small(*len)[*off..]);
                        *off += took;
                        if took == 0 {
                            return false;
                        }
                    }
                    self.pend = Pend::None;
                }
            }
        }
    }

    /// Gives back the segment being read (and anything waiting in it).
    pub fn take_seg(&mut self) -> Option<RxSeg> {
        self.pend = Pend::None;
        self.cur.take()
    }
}

/// Counters of the reader on the APP core (feature `stats`, the bring-up build's: production
/// does not measure).
#[cfg(feature = "stats")]
pub struct Stats {
    pub segs: AtomicU32,
    pub bytes: AtomicU32,
    /// Steps in which the job took less than offered (playout or event queue full).
    pub blocked: AtomicU32,
    /// Longest time from a frame being queued for the reader to its being taken, µs
    /// (approximately: from the reader's wake to its step).
    pub busy_us: AtomicU32,
    pub steps: AtomicU32,
    /// Most segments parked for the feed's connection at a time (seen by `tcp::pump_feed`).
    pub park_max: AtomicU32,
    /// Most segments in the queue to the reader when the reader looked.
    pub queued_max: AtomicU32,
    /// Time in the record layer (decrypting in place) and in the job (parsing, playout), µs.
    pub open_us: AtomicU32,
    pub feed_us: AtomicU32,
    /// From a segment queued for the idle reader to the reader taking it: the longest, the
    /// sum and how many (µs).
    pub wake_max_us: AtomicU32,
    pub wake_sum_us: AtomicU32,
    pub wakes: AtomicU32,
}

#[cfg(feature = "stats")]
pub static STATS: Stats = Stats {
    segs: AtomicU32::new(0),
    bytes: AtomicU32::new(0),
    blocked: AtomicU32::new(0),
    busy_us: AtomicU32::new(0),
    steps: AtomicU32::new(0),
    park_max: AtomicU32::new(0),
    queued_max: AtomicU32::new(0),
    open_us: AtomicU32::new(0),
    feed_us: AtomicU32::new(0),
    wake_max_us: AtomicU32::new(0),
    wake_sum_us: AtomicU32::new(0),
    wakes: AtomicU32::new(0),
};

/// Microseconds now (wrapping), never 0.
#[cfg(feature = "stats")]
pub fn now_us() -> u32 {
    (Instant::now().as_micros() as u32).max(1)
}

/// An offloaded connection's receive side, run by the APP core.
pub struct Job {
    pub rx: RxState,
    plain: *mut dyn Plain,
    /// The peer asked for our KeyUpdate (the PRO core's writer sends it).
    pub update_requested: AtomicBool,
    /// A received record failed its tag: the PRO core's writer closes with this alert.
    pub alert: AtomicU8,
    ended: bool,
}

// SAFETY: the job moves to the APP core as a whole; `plain` is the platform's job, made to be
// run there (`grokvoice::RxOffload::offload`'s contract)
unsafe impl Send for Job {}

impl Job {
    /// `plain` must stay valid until the job is removed and dropped.
    pub fn new(rx: RxState, plain: *mut dyn Plain) -> Self {
        Self {
            rx,
            plain,
            update_requested: AtomicBool::new(false),
            alert: AtomicU8::new(0),
            ended: false,
        }
    }

    /// The platform's job (to drop it after the removal).
    pub fn plain(&self) -> *mut dyn Plain {
        self.plain
    }

    /// Up to a few segments' worth of work.
    fn step(&mut self) -> Step {
        if self.ended {
            return Step::Idle;
        }
        // SAFETY: valid while the job is installed (its owner removes the job first)
        let plain = unsafe { &mut *self.plain };
        let mut given = 0;
        #[cfg(feature = "stats")]
        let (mut open_us, mut feed_us) = (0u32, 0u32);
        let mut out = Step::More;
        for _ in 0..16 {
            #[cfg(feature = "stats")]
            let t = Instant::now();
            let done = self.rx.deliver(&mut |d| plain.feed(d));
            #[cfg(feature = "stats")]
            let t2 = Instant::now();
            #[cfg(feature = "stats")]
            {
                feed_us += (t2 - t).as_micros() as u32;
            }
            if !done {
                #[cfg(feature = "stats")]
                STATS.blocked.fetch_add(1, Ordering::Relaxed);
                out = Step::Blocked;
                break;
            }
            let adv = self.rx.advance();
            #[cfg(feature = "stats")]
            {
                open_us += t2.elapsed().as_micros() as u32;
            }
            match adv {
                Ok(Adv::Ready) => {}
                Ok(Adv::NeedSeg) => match {
                    #[cfg(feature = "stats")]
                    STATS
                        .queued_max
                        .fetch_max(FEED.to_reader.len() as u32, Ordering::Relaxed);
                    FEED.to_reader.pop()
                } {
                    Some(seg) => {
                        #[cfg(feature = "stats")]
                        {
                            let at = FEED.filled_at.swap(0, Ordering::Relaxed);
                            if at != 0 {
                                let us = now_us().wrapping_sub(at);
                                STATS.wake_max_us.fetch_max(us, Ordering::Relaxed);
                                STATS.wake_sum_us.fetch_add(us, Ordering::Relaxed);
                                STATS.wakes.fetch_add(1, Ordering::Relaxed);
                            }
                            STATS.segs.fetch_add(1, Ordering::Relaxed);
                            STATS.bytes.fetch_add(seg.len() as u32, Ordering::Relaxed);
                        }
                        self.rx.set_seg(seg);
                    }
                    None => {
                        let end = FEED.end.load(Ordering::Acquire);
                        if end != 0 {
                            // (a clean end only between records: never inside one)
                            let cut = self.rx.rec.end().is_err();
                            if cut && end == 1 {
                                log::warn!("tls reader: {}", tlsrec::Error::Truncated);
                            }
                            plain.end(end == 2 || cut);
                            self.ended = true;
                        }
                        out = Step::Idle;
                        break;
                    }
                },
                Ok(Adv::Done(seg)) => {
                    // back to the radio, from here
                    drop(seg);
                    given += 1;
                }
                Ok(Adv::Closed) => {
                    plain.end(false);
                    self.ended = true;
                    out = Step::Idle;
                    break;
                }
                Err(e) => {
                    log::warn!("tls reader: {e}");
                    if e == tlsrec::Error::BadRecordMac {
                        self.alert
                            .store(tlsrec::ALERT_BAD_RECORD_MAC, Ordering::Release);
                    }
                    plain.end(true);
                    self.ended = true;
                    out = Step::Idle;
                    break;
                }
            }
            if self.rx.rec.take_update_request() {
                self.update_requested.store(true, Ordering::Release);
            }
        }
        #[cfg(feature = "stats")]
        {
            STATS.open_us.fetch_add(open_us, Ordering::Relaxed);
            STATS.feed_us.fetch_add(feed_us, Ordering::Relaxed);
        }
        if self.ended {
            JOB_ENDED.store(true, Ordering::Release);
        }
        // the window follows the job's room; tell the PRO core when it has grown
        let room = plain.room().min(u32::MAX as usize) as u32;
        let old = FEED.room.swap(room, Ordering::AcqRel);
        if given > 0 || room > old.saturating_add(4096) {
            // the PRO core gives the reader more and moves the window on
            crate::tcp::kick();
        }
        out
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    /// More to do now.
    More,
    /// The job takes nothing (playout full): try again shortly.
    Blocked,
    /// Nothing to read.
    Idle,
}

/// 0: free, 1: the APP core's reader is in a step, 2: the PRO core changes the job.
pub static LOCK: AtomicU8 = AtomicU8::new(0);
/// The job the APP core runs (null: none).
pub static CURRENT: AtomicPtr<Job> = AtomicPtr::new(core::ptr::null_mut());

/// PRO core: installs or removes the job (spinning while the reader is in a step), and returns
/// the one that was installed.
pub fn swap_job(job: *mut Job) -> *mut Job {
    while LOCK
        .compare_exchange(0, 2, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    let old = CURRENT.swap(job, Ordering::AcqRel);
    JOB_ENDED.store(false, Ordering::Release);
    LOCK.store(0, Ordering::Release);
    WAKE.wake();
    old
}

/// The reader, for good: the APP core's task.
pub async fn run() -> ! {
    loop {
        // wait for work: a wake (segments, the connection's end, a job installed), or — while a
        // job is installed — now and then anyway; without a job only its installation wakes
        let woke = poll_fn(|cx| {
            WAKE.register(cx.waker());
            let job = !CURRENT.load(Ordering::Acquire).is_null();
            let work = !FEED.to_reader.is_empty() || FEED.end.load(Ordering::Acquire) != 0;
            if job && work && !JOB_ENDED.load(Ordering::Acquire) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        });
        if CURRENT.load(Ordering::Acquire).is_null() {
            woke.await;
        } else {
            let _ = embassy_time::with_timeout(Duration::from_millis(20), woke).await;
        }
        loop {
            if LOCK
                .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                break;
            }
            let p = CURRENT.load(Ordering::Acquire);
            let step = if p.is_null() {
                Step::Idle
            } else {
                #[cfg(feature = "stats")]
                let t = Instant::now();
                // SAFETY: installed, and not removed while `LOCK` is ours
                let s = unsafe { (*p).step() };
                #[cfg(feature = "stats")]
                {
                    let us = t.elapsed().as_micros() as u32;
                    STATS.busy_us.fetch_max(us, Ordering::Relaxed);
                    STATS.steps.fetch_add(1, Ordering::Relaxed);
                }
                s
            };
            LOCK.store(0, Ordering::Release);
            match step {
                // (the speaker, the microphone and the screen share this core)
                Step::More => embassy_futures::yield_now().await,
                Step::Blocked => Timer::after(Duration::from_millis(3)).await,
                Step::Idle => break,
            }
        }
    }
}
