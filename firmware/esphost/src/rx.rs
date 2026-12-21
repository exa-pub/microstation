//! Received station frames, where the SD host's DMA put them.
//!
//! A read brings what the slave has queued, frames back to back, into one of [`BUFS`] buffers
//! of internal RAM (cache-line aligned: the DMA writes them without a bounce). Each Ethernet
//! frame in it becomes an [`RxFrame`]: a place in that buffer. A buffer is free again when its
//! last frame is dropped. A frame cut off at the end of a read is copied to the front of the
//! next buffer, the only copy on this path.
use core::{
    cell::RefCell,
    sync::atomic::{AtomicU8, AtomicU32, Ordering::*},
    task::Waker,
};

use critical_section::Mutex;
use embassy_sync::waitqueue::WakerRegistration;
use heapless::Deque;

/// Bytes of a receive buffer: several frames of the slave's largest (1536).
pub const BUF: usize = 8192;
/// Receive buffers (64 kB of internal RAM).
pub const BUFS: usize = 8;
/// Frames that may wait for the network task.
pub const QUEUE: usize = 32;
/// Reading pauses while fewer places than this are left in the queue (a read brings at most
/// [`BUF`] / 64 frames, but rarely more than a few).
pub const MARGIN: usize = 8;

#[repr(C, align(64))]
pub(crate) struct Buf(pub(crate) [u8; BUF]);

static mut POOL: [Buf; BUFS] = [const { Buf([0; BUF]) }; BUFS];

/// Users of each buffer: its frames alive, and the reader while it fills it.
static REFS: [AtomicU8; BUFS] = [const { AtomicU8::new(0) }; BUFS];

/// Frames the queue had no room for.
pub static DROPPED: AtomicU32 = AtomicU32::new(0);
/// The most frames the queue held.
pub static PEAK: AtomicU32 = AtomicU32::new(0);

struct Queue {
    frames: Deque<RxFrame, QUEUE>,
    /// the network task
    rx: WakerRegistration,
    /// the link task, waiting for a buffer or for room
    room: WakerRegistration,
}

static Q: Mutex<RefCell<Queue>> = Mutex::new(RefCell::new(Queue {
    frames: Deque::new(),
    rx: WakerRegistration::new(),
    room: WakerRegistration::new(),
}));

/// A received station frame (Ethernet II) in a receive buffer, until it is dropped.
#[derive(Debug)]
pub struct RxFrame {
    buf: u8,
    start: u16,
    len: u16,
}

impl RxFrame {
    /// The frame, from its Ethernet header.
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: this frame's bytes, written before it was made and not again while it lives
        unsafe {
            let p = (&raw const POOL[self.buf as usize].0).cast::<u8>();
            core::slice::from_raw_parts(p.add(self.start as usize), self.len as usize)
        }
    }

    /// The frame, to be changed in place.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: as above; no other frame overlaps it
        unsafe {
            let p = (&raw mut POOL[self.buf as usize].0).cast::<u8>();
            core::slice::from_raw_parts_mut(p.add(self.start as usize), self.len as usize)
        }
    }
}

impl Drop for RxFrame {
    fn drop(&mut self) {
        if REFS[self.buf as usize].fetch_sub(1, AcqRel) == 1 {
            critical_section::with(|cs| Q.borrow_ref_mut(cs).room.wake());
        }
    }
}

/// The oldest received frame, if any.
pub fn sta_rx_pop() -> Option<RxFrame> {
    let f = critical_section::with(|cs| {
        let mut q = Q.borrow_ref_mut(cs);
        let f = q.frames.pop_front();
        if f.is_some() && q.frames.len() + 1 == QUEUE - MARGIN {
            q.room.wake();
        }
        f
    });
    f
}

/// Wake `waker` when a frame is received.
pub fn sta_rx_register_waker(waker: &Waker) {
    critical_section::with(|cs| Q.borrow_ref_mut(cs).rx.register(waker));
}

/// Frames received and not yet dropped.
pub fn sta_rx_held() -> usize {
    critical_section::with(|cs| Q.borrow_ref(cs).frames.len())
}

/// A buffer the reader fills, held until it hands it over.
pub(crate) struct Fill {
    pub(crate) idx: usize,
}

impl Fill {
    pub(crate) fn bytes_ref(&self) -> &[u8; BUF] {
        // SAFETY: the reader's buffer; frames handed on are only read through it
        unsafe { &(*(&raw const POOL[self.idx])).0 }
    }

    pub(crate) fn bytes(&mut self) -> &mut [u8; BUF] {
        // SAFETY: a free buffer, the reader's alone until `done`
        unsafe { &mut (*(&raw mut POOL[self.idx])).0 }
    }

    /// The frame at `start..start + len` of this buffer to the queue; `false` if it is full.
    pub(crate) fn push(&self, start: usize, len: usize) -> bool {
        REFS[self.idx].fetch_add(1, AcqRel);
        let frame = RxFrame {
            buf: self.idx as u8,
            start: start as u16,
            len: len as u16,
        };
        let r = critical_section::with(|cs| {
            let mut q = Q.borrow_ref_mut(cs);
            match q.frames.push_back(frame) {
                Ok(()) => {
                    PEAK.fetch_max(q.frames.len() as u32, Relaxed);
                    q.rx.wake();
                    Ok(())
                }
                Err(f) => Err(f),
            }
        });
        // (dropped outside the critical section)
        match r {
            Ok(()) => true,
            Err(_frame) => {
                DROPPED.fetch_add(1, Relaxed);
                false
            }
        }
    }
}

impl Drop for Fill {
    fn drop(&mut self) {
        REFS[self.idx].fetch_sub(1, AcqRel);
    }
}

/// A free buffer, if one is free and the queue has room.
pub(crate) fn take() -> Option<Fill> {
    critical_section::with(|cs| {
        if Q.borrow_ref(cs).frames.len() + MARGIN > QUEUE {
            return None;
        }
        REFS.iter()
            .position(|r| r.compare_exchange(0, 1, AcqRel, Relaxed).is_ok())
            .map(|idx| Fill { idx })
    })
}

/// Whether [`take`] would give a buffer; if not, `waker` is woken when that changes.
pub(crate) fn room(waker: &Waker) -> bool {
    critical_section::with(|cs| {
        let mut q = Q.borrow_ref_mut(cs);
        if q.frames.len() + MARGIN <= QUEUE && REFS.iter().any(|r| r.load(Acquire) == 0) {
            return true;
        }
        q.room.register(waker);
        false
    })
}
