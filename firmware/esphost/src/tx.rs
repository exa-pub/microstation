//! Frames to the slave: each is copied into a slot of internal RAM behind the room for its
//! header, and the link task writes it when the slave has a buffer for it. One slot is the
//! control path's, so a full data queue never holds back an RPC.
use core::{
    cell::RefCell,
    sync::atomic::{AtomicBool, AtomicU32, Ordering::*},
    task::Waker,
};

use critical_section::Mutex;
use embassy_sync::{
    blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal, waitqueue::WakerRegistration,
};
use esphosted::frame::{HEADER, Iface, MAX_FRAME, MAX_PAYLOAD};
use heapless::Deque;

/// Data slots: frames the stack may have on their way at a time.
pub const SLOTS: usize = 6;
/// The control path's slot.
const CTL: usize = SLOTS;

#[repr(C, align(64))]
pub(crate) struct Slot(pub(crate) [u8; MAX_FRAME]);

static mut BUFS: [Slot; SLOTS + 1] = [const { Slot([0; MAX_FRAME]) }; SLOTS + 1];

/// A queued frame: its slot, interface, payload length, flags and packet type.
#[derive(Clone, Copy)]
pub(crate) struct Out {
    pub(crate) slot: usize,
    pub(crate) iface: Iface,
    pub(crate) len: usize,
    pub(crate) flags: u8,
    pub(crate) pkt_type: u8,
}

struct State {
    /// data frames, oldest first
    ready: Deque<Out, SLOTS>,
    /// the control frame
    ctl: Option<Out>,
    /// data slots in use (bit n)
    used: u8,
    /// the stack, waiting for a slot
    tx: WakerRegistration,
}

static S: Mutex<RefCell<State>> = Mutex::new(RefCell::new(State {
    ready: Deque::new(),
    ctl: None,
    used: 0,
    tx: WakerRegistration::new(),
}));

/// The link task: there is something to write.
pub(crate) static PENDING: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// The control slot is free again.
static CTL_FREE: Signal<CriticalSectionRawMutex, ()> = Signal::new();
static CTL_BUSY: AtomicBool = AtomicBool::new(false);

/// Frames refused for want of a slot.
pub static FULL: AtomicU32 = AtomicU32::new(0);

/// May a frame be sent now (link up, a slot free)?
pub fn sta_can_send() -> bool {
    crate::link_up() && critical_section::with(|cs| S.borrow_ref(cs).used != (1 << SLOTS) - 1)
}

/// Send one Ethernet frame (copied); `false` if the link is down or no slot is free.
pub fn sta_send(frame: &mut [u8]) -> bool {
    if !crate::link_up() || frame.len() > MAX_PAYLOAD {
        return false;
    }
    let slot = critical_section::with(|cs| {
        let mut s = S.borrow_ref_mut(cs);
        let free = (!s.used).trailing_zeros() as usize;
        if free >= SLOTS {
            return None;
        }
        s.used |= 1 << free;
        Some(free)
    });
    let Some(slot) = slot else {
        FULL.fetch_add(1, Relaxed);
        return false;
    };
    // (a slot just taken: ours until it is queued)
    self::slot(slot)[HEADER..HEADER + frame.len()].copy_from_slice(frame);
    critical_section::with(|cs| {
        let out = Out {
            slot,
            iface: Iface::Sta,
            len: frame.len(),
            flags: 0,
            pkt_type: 0,
        };
        let _ = S.borrow_ref_mut(cs).ready.push_back(out);
    });
    PENDING.signal(());
    true
}

/// Wake `waker` when a slot is free again.
pub fn sta_tx_register_waker(waker: &Waker) {
    critical_section::with(|cs| S.borrow_ref_mut(cs).tx.register(waker));
}

/// Queues a control frame (SERIAL or PRIV) whose payload `fill` writes; waits for the control
/// slot. `fill` gets the payload's room and returns its length.
pub(crate) async fn send_control(
    iface: Iface,
    flags: u8,
    pkt_type: u8,
    fill: impl FnOnce(&mut [u8]) -> usize,
) {
    while CTL_BUSY.swap(true, Acquire) {
        CTL_FREE.wait().await;
    }
    // (the control slot, taken above)
    let payload = &mut slot(CTL)[HEADER..];
    let len = fill(payload);
    critical_section::with(|cs| {
        S.borrow_ref_mut(cs).ctl = Some(Out {
            slot: CTL,
            iface,
            len,
            flags,
            pkt_type,
        });
    });
    PENDING.signal(());
}

/// The next frame to write: the control frame first.
pub(crate) fn next() -> Option<Out> {
    critical_section::with(|cs| {
        let s = S.borrow_ref(cs);
        s.ctl.or_else(|| s.ready.front().copied())
    })
}

/// The slot's bytes.
pub(crate) fn slot(slot: usize) -> &'static mut [u8; MAX_FRAME] {
    // SAFETY: a slot has one user at a time: the sender until it is queued, then the link
    // task until `done`
    unsafe { &mut (*(&raw mut BUFS[slot])).0 }
}

/// `out` (the last [`next`]) is written, or dropped: its slot is free.
pub(crate) fn done(out: Out) {
    critical_section::with(|cs| {
        let mut s = S.borrow_ref_mut(cs);
        if out.slot == CTL {
            s.ctl = None;
        } else {
            s.ready.pop_front();
            s.used &= !(1 << out.slot);
            s.tx.wake();
        }
    });
    if out.slot == CTL {
        CTL_BUSY.store(false, Release);
        CTL_FREE.signal(());
    }
}

/// Drops the queued control frame (the slave that was to read it restarted).
pub(crate) fn flush_control() {
    if let Some(out) = critical_section::with(|cs| S.borrow_ref(cs).ctl) {
        done(out);
    }
}

/// Drops every queued data frame (the link went down).
pub(crate) fn flush_data() {
    critical_section::with(|cs| {
        let mut s = S.borrow_ref_mut(cs);
        s.ready.clear();
        s.used = 0;
        s.tx.wake();
    });
}
