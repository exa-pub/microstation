//! The station's own receive path (ESP32): the MAC's receive descriptor ring is ours, and data
//! frames from the access point go from the ring to the stack's queue without the WiFi
//! library. Why: `docs/decisions/wifi-rx-ring.md`. The registers and descriptor layout used
//! below were read from the disassembly of `libpp.a` (esp-wifi-sys-esp32 0.3.0) and confirmed
//! on boards; register names follow esp32-open-mac.
//!
//! **What the library did per frame** (`wdevProcessRxSucDataAll` → `wDev_ProcessRxSucData` →
//! `wDev_IndicateFrame` / `wDev_IndicateAmpdu`): allocate a buffer (`esf_buf_alloc`, a heap
//! block under the allocator's lock), copy the frame out of the DMA buffer into it, give the
//! descriptor back, queue the buffer for its thread with a second event (`lmacRxDone` →
//! `pp_post`), then `ppRxPkt` → `sta_input`: reordering of a block-ack session, the CCMP
//! replay check, 802.11 → Ethernet, the callback into esp-radio.
//!
//! **What this module does** (in the library's thread, on the receive event the interrupt
//! posts; `blobpatch.rs` puts our functions in the library's place):
//!
//! * the ring: [`wDev_Rxbuf_Init`] makes `static_rx_buf_num` descriptors over one contiguous
//!   block of internal RAM, so that a frame the MAC writes across two descriptors lies in one
//!   piece; [`wDev_AppendRxBlocks`] (the library's slow path gives its descriptors back
//!   through it) and our own frees put descriptors back in ring order, so that it stays so.
//! * [`wdevProcessRxSucDataAll`]: walks the finished frames from the ring's head. A PPDU — one
//!   frame, or an A-MPDU, which the MAC writes as a stream of `[4-byte header][MPDU]`
//!   subframes — is parsed in place. A CCMP data frame from the access point to us (decrypted
//!   by the MAC: its key is in the MAC's key table) is turned into an Ethernet frame in place
//!   (14 bytes written over the end of its 802.11 and LLC headers), put in order (block-ack
//!   reordering per TID), checked against replays (the packet number per TID), and queued for
//!   the stack as a pointer into the ring. Everything else — management, control, EAPOL,
//!   broadcast, unprotected, fragments, A-MSDU, errors — goes to the library's own
//!   `wDev_ProcessRxSucData` as before (a frame inside an A-MPDU that is not ours is copied
//!   into a library buffer the way `wDev_IndicateAmpdu` does it).
//! * the stack frees a frame ([`free`]): its descriptors return to the ring.
//! * backpressure: while the stack's queue has fewer than `rxpace::HOLD_MARGIN` places, the
//!   ring is not drained; it fills, and the MAC stops acknowledging, so the access point keeps
//!   the frames (as `rxpace` did by holding the whole library thread — sending goes on now).
//!
//! A frame is copied (into a block of the internal heap, as the library copies every frame)
//! only when it spans the end of the ring or a gap in its order, or when the MAC has few
//! descriptors left ([`COPY_BELOW`]).
use core::{
    ptr::null_mut,
    sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
};

use super::{
    DATA_QUEUE_RX_STA, RX_HELD, RX_QUEUE_DROPPED, RX_QUEUE_PEAK, private::PacketBuffer, rx_room,
    rxpace,
};
use crate::{hal::ram, sys::c_types::c_void};

// ---- the WiFi library's symbols used here

#[repr(C)]
pub(crate) struct Desc {
    /// `size:12 length:12 _:5 err_eof:1 eof:1 owner:1`
    w0: u32,
    buf: *mut u8,
    next: *mut Desc,
}

/// The library's receive bookkeeping (first words; the rest is not ours).
#[repr(C)]
struct WDevCtrl {
    /// The oldest descriptor the library has not looked at yet (the MAC's list starts here).
    head: *mut Desc,
    /// The last descriptor of the MAC's list.
    tail: *mut Desc,
    /// The descriptor array (the library's `wDev_Rxbuf_Deinit` frees it).
    array: *mut Desc,
}

unsafe extern "C" {
    static mut wDevCtrl: WDevCtrl;
    /// The library's transmit/receive state; `+0x3c4`: the size of a receive buffer.
    static pTxRx: *mut u8;
    /// The library's build configuration; word 6: A-MSDU reception (larger buffers).
    static g_wifi_menuconfig: [u32; 8];
    fn wDev_ProcessRxSucData(eof: *mut Desc, count: u16, arg: u32);
    fn wdev_csi_len_align(buf: *const u8) -> u16;
    fn lmacRxDone(eb: *mut c_void);
    fn lmacProcessRxSucData();
    fn esf_buf_alloc(a: u32, typ: u32, size: u32) -> *mut c_void;
    fn esf_buf_recycle(eb: *mut c_void);
    fn pm_on_data_rx(ta: *const u8, ifidx: u32, ra: *const u8, flags: u32);
    fn rc_get_trc(ifidx: u32, ta: *const u8) -> *mut c_void;
    fn rcUpdateRxDone(trc: *mut c_void, rxctrl: *const u8);
    fn blb_wifi_set_sta_key_internal(
        alg: i32,
        addr: *const u8,
        key_idx: i32,
        set_tx: i32,
        seq: *const u8,
        seq_len: usize,
        key: *const u8,
        key_len: usize,
        key_flag: u32,
    ) -> i32;
}

// ---- MAC registers (esp32-open-mac's names in brackets)

const MAC: usize = 0x3FF7_3000;
/// RX control: bit 0 reload the descriptor list (self-clearing), bit 31 RX enable [RX_CTRL].
const RX_CTRL: usize = MAC + 0x084;
/// The list's first descriptor [RX_DESCR_BASE].
const RX_BASE: usize = MAC + 0x088;
/// The descriptor the MAC fills next; reads 0x3FF0_0000 when it has run out [RX_DESCR_NEXT].
const RX_NEXT: usize = MAC + 0x08c;
/// The last descriptor the MAC finished [RX_DESCR_LAST].
const RX_LAST: usize = MAC + 0x090;

fn reg(a: usize) -> u32 {
    // SAFETY: a register of the WiFi MAC
    unsafe { (a as *const u32).read_volatile() }
}

fn reg_write(a: usize, v: u32) {
    // SAFETY: a register of the WiFi MAC
    unsafe { (a as *mut u32).write_volatile(v) }
}

const NULL_DESC: u32 = 0x3FF0_0000;

// ---- knobs and counters

/// The ring is ours (set by [`wDev_Rxbuf_Init`]).
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Below this many descriptors left to the MAC, descriptors held for [`SKIP_US`] are passed
/// over by the ring's order, and a frame given back whose descriptor is next in that order
/// wakes the library's thread at once to give it back (else that waits for the next receive
/// event).
pub static WAKE_BELOW: AtomicU32 = AtomicU32::new(8);
/// With fewer descriptors than this left to the MAC, a frame is copied into a block of the
/// internal heap (as the WiFi library copies every frame) and its descriptors are free at
/// once: frames a reader holds never keep the MAC short (beacons included). 4: a third fewer
/// copies than 6 with a ring of 16, the MAC never ran dry (`docs/decisions/wifi-rx-ring.md`).
pub static COPY_BELOW: AtomicU32 = AtomicU32::new(4);
/// A copy into the internal heap is made only while this many bytes stay free after it; below,
/// the frame is dropped as when the heap has no block ([`RESERVE_DROPS`]): what the ring copies
/// never takes the heap the WiFi library, TLS and the call need (0: no reserve).
pub static COPY_RESERVE: AtomicU32 = AtomicU32::new(16 * 1024);
/// With the MAC short of descriptors: a descriptor whose frame has been held this long, µs,
/// is passed over by the ring's order (a younger one is waited for).
pub static SKIP_US: AtomicU32 = AtomicU32::new(2_000);
/// Descriptors of the ring (set before the controller starts; 0: the library's
/// `static_rx_buf_num`, which its configuration check limits to 25).
pub static RING_WANT: AtomicU32 = AtomicU32::new(0);
/// How long a hole in a block-ack sequence is waited for, µs.
pub static REORDER_TIMEOUT_US: AtomicU32 = AtomicU32::new(50_000);

// (FRAMES, AMPDUS, COPIED_SHORT, RETRIES and DATA_SEEN count per frame for the bring-up
// console only: `station-trace`; 0 in production)

/// Data frames handed to the stack by the fast path.
pub static FRAMES: AtomicU32 = AtomicU32::new(0);
/// Of them, the ones copied into a block of the internal heap (not in one piece — across the
/// ring's end or a descriptor passed over — or the MAC short: [`COPY_BELOW`]).
pub static COPIED: AtomicU32 = AtomicU32::new(0);
/// Frames dropped because the frames alive had reached the receive queue's capacity after a
/// hold had run out (the last resort; counted in `RX_QUEUE_DROPPED` too).
pub static DROPPED: AtomicU32 = AtomicU32::new(0);
/// PPDUs handed to the library's own path.
pub static SLOW: AtomicU32 = AtomicU32::new(0);
/// Subframes of an A-MPDU handed to the library (copied into one of its buffers).
pub static SLOW_SUB: AtomicU32 = AtomicU32::new(0);
/// QoS data frames of the access point that went to the library (their places in the
/// window are kept by placeholders).
pub static SLOW_DATA: AtomicU32 = AtomicU32::new(0);
/// Subframes of an A-MPDU received with an error (dropped).
pub static ERRORS: AtomicU32 = AtomicU32::new(0);
/// A-MPDUs seen.
pub static AMPDUS: AtomicU32 = AtomicU32::new(0);
/// Frames that waited for a hole in their block-ack sequence.
pub static REORDERED: AtomicU32 = AtomicU32::new(0);
/// Holes given up after [`REORDER_TIMEOUT_US`].
pub static REORDER_TIMEOUTS: AtomicU32 = AtomicU32::new(0);
/// Frames dropped as duplicates (their place in the window taken).
pub static DUPLICATES: AtomicU32 = AtomicU32::new(0);
/// Windows started again after a window's worth of frames in a row behind them.
pub static RESYNCS: AtomicU32 = AtomicU32::new(0);
/// Frames behind the window (already handed up, or their hole given up), dropped.
pub static LATE: AtomicU32 = AtomicU32::new(0);
/// Frames dropped by the replay check (packet number not above the last one of its TID).
pub static REPLAYS: AtomicU32 = AtomicU32::new(0);
/// Block-ack requests of the access point to us seen.
pub static BARS_SEEN: AtomicU32 = AtomicU32::new(0);
/// Block-ack requests that moved a window.
pub static BARS: AtomicU32 = AtomicU32::new(0);
/// Frames dropped because the internal heap had no block for a copy.
pub static NO_MEM: AtomicU32 = AtomicU32::new(0);
/// Frames dropped instead of copied because the copy would have left less than
/// [`COPY_RESERVE`] of the internal heap free.
pub static RESERVE_DROPS: AtomicU32 = AtomicU32::new(0);
/// Copies made because the MAC was short of descriptors ([`COPY_BELOW`]; of [`COPIED`]).
pub static COPIED_SHORT: AtomicU32 = AtomicU32::new(0);
/// Data frames to us that the access point sent again (retry bit).
pub static RETRIES: AtomicU32 = AtomicU32::new(0);
/// Data frames to us seen in the ring (of them [`RETRIES`] sent again).
pub static DATA_SEEN: AtomicU32 = AtomicU32::new(0);
/// Times a descriptor went back to a MAC that had run out of them.
pub static MAC_DRY: AtomicU32 = AtomicU32::new(0);
/// Copies of frames across the ring's end (of [`COPIED`]).
pub static COPIED_WRAP: AtomicU32 = AtomicU32::new(0);
/// Descriptors skipped by the ring's order while their frame was held ([`SKIP_US`]).
pub static SKIPPED: AtomicU32 = AtomicU32::new(0);
/// Frames given back that woke the library's thread.
pub static WAKES: AtomicU32 = AtomicU32::new(0);
/// The fewest descriptors the MAC had (whoever reads it may set it to `u32::MAX`).
pub static RING_LEAST: AtomicU32 = AtomicU32::new(u32::MAX);
/// Descriptors in the ring.
pub static RING_SIZE: AtomicU32 = AtomicU32::new(0);
/// Bytes per descriptor.
pub static RING_BUF: AtomicU32 = AtomicU32::new(0);
/// Pairwise keys installed (each resets the replay counters and the reorder windows).
pub static KEYS: AtomicU32 = AtomicU32::new(0);

/// Is the own receive path running?
pub fn active() -> bool {
    ACTIVE.load(Relaxed)
}

/// The clock of the library thread's work: read once per receive event (reading the ESP32's
/// timer waits for it to latch: it showed in profiles with a read per frame and per window).
static EVENT_NOW: AtomicU32 = AtomicU32::new(0);

#[ram]
fn ev_now() -> u32 {
    EVENT_NOW.load(Relaxed)
}

/// µs from `since` to `now` (clock values of [`now`]); 0 if `since` is later — a start time is
/// stored `| 1` (0 means "none"), one microsecond after the clock read in the same event. (As
/// a plain `wrapping_sub` that read as 71 minutes: a reorder hole of the same receive event was
/// given up at once, the access point's retry of the frame arrived "behind the window" and
/// was dropped, and TCP had to send it again — 25–100 segments per MB on a weak link.)
#[ram]
fn elapsed(now: u32, since: u32) -> u32 {
    let e = now.wrapping_sub(since);
    if (e as i32) < 0 { 0 } else { e }
}

fn now() -> u32 {
    esp_hal::time::Instant::now()
        .duration_since_epoch()
        .as_micros() as u32
}

// ---- state shared with the stack's task (frees) — everything else is the library thread's

/// Descriptors referenced by frames not yet given back, per descriptor (frames are given back
/// on either core: atomics, no lock).
static REFS: [AtomicU32; MAX_DESC] = [const { AtomicU32::new(0) }; MAX_DESC];
/// When each descriptor's frames were handed up (µs).
static HANDED: [AtomicU32; MAX_DESC] = [const { AtomicU32::new(0) }; MAX_DESC];
/// Descriptors processed and no longer referenced, not yet back in the MAC's list.
static FREED: [AtomicU32; MAX_DESC / 32] = [const { AtomicU32::new(0) }; MAX_DESC / 32];

/// Descriptors in the MAC's list (appended and not yet processed).
static IN_LIST: AtomicU32 = AtomicU32::new(0);
/// `Ring::next_rel`, readable by [`consumed`].
static NEXT_REL: AtomicU32 = AtomicU32::new(0);
/// A hold is on: µs when it began (0: none).
static HELD_SINCE: AtomicU32 = AtomicU32::new(0);
/// A pairwise key was installed: the library thread resets its per-TID state.
static KEY_RESET: AtomicBool = AtomicBool::new(false);
/// The access point's address (from the pairwise key), our address.
static mut PEER: [u8; 6] = [0; 6];
static mut OWN: [u8; 6] = [0; 6];

/// The most descriptors a ring may have (the per-descriptor tables are static: 3 words each).
const MAX_DESC: usize = 32;

// ---- the ring

struct Ring {
    desc: *mut Desc,
    buf: *mut u8,
    n: usize,
    b: usize,
    /// The descriptor expected after the list's tail, in ring order.
    next_rel: usize,
}

static mut RING: Ring = Ring {
    desc: null_mut(),
    buf: null_mut(),
    n: 0,
    b: 0,
    next_rel: 0,
};

fn ring() -> &'static mut Ring {
    // SAFETY: the ring is set up once, and its fields are used by the library thread only
    unsafe { &mut *core::ptr::addr_of_mut!(RING) }
}

impl Ring {
    fn index(&self, d: *const Desc) -> usize {
        (d as usize - self.desc as usize) / core::mem::size_of::<Desc>()
    }

    fn at(&self, i: usize) -> *mut Desc {
        // SAFETY: i < n
        unsafe { self.desc.add(i) }
    }

    #[ram]
    /// Back into the MAC's list, at its tail (the library's `wDev_AppendRxBlocks` for one
    /// descriptor, without its canaries: our buffers are contiguous).
    fn append(&mut self, i: usize) {
        let d = self.at(i);
        let b = self.b as u32;
        // SAFETY: a descriptor of ours that the MAC does not own; the list's tail is linked
        // with the MAC told to reload, interrupts off as the library does it
        unsafe {
            (*d).w0 = (1 << 31) | (b << 12) | b;
            (*d).next = null_mut();
            // (only this thread links descriptors into the list; the MAC follows `next`)
            let ctrl = &mut *core::ptr::addr_of_mut!(wDevCtrl);
            if ctrl.head.is_null() {
                ctrl.head = d;
                ctrl.tail = d;
                reg_write(RX_BASE, d as u32);
            } else {
                (*ctrl.tail).next = d;
                ctrl.tail = d;
                reg_write(RX_CTRL, reg(RX_CTRL) | 1);
            }
            // the reload is quick; the library waits for it too
            let mut spin = 100_000;
            while reg(RX_CTRL) & 1 != 0 && spin > 0 {
                spin -= 1;
            }
            // the MAC had run out of descriptors: start it again at the one after its last
            if reg(RX_NEXT) == NULL_DESC {
                MAC_DRY.fetch_add(1, Relaxed);
                let last = (reg(RX_LAST) | NULL_DESC) as *mut Desc;
                if last != d && !last.is_null() && dram(last as u32) {
                    let next = (*last).next;
                    if !next.is_null() {
                        reg_write(RX_BASE, next as u32);
                    }
                }
            }
        }
        IN_LIST.fetch_add(1, Relaxed);
        self.set_next((i + 1) % self.n);
    }

    /// The descriptor that goes back next in ring order (also for [`consumed`], on either core).
    fn set_next(&mut self, i: usize) {
        self.next_rel = i;
        NEXT_REL.store(i as u32, Relaxed);
    }

    /// Puts freed descriptors back in ring order, so that the buffers of consecutive
    /// descriptors in the MAC's list follow each other in memory (a frame the MAC writes across
    /// them lies in one piece). With fewer than [`WAKE_BELOW`] left to the MAC, a descriptor
    /// whose frame has been held for [`SKIP_US`] is passed over (it comes back on the next lap;
    /// a frame written across the jump is copied); a younger one is waited for.
    #[ram]
    fn release(&mut self) {
        if self.n == 0 {
            return;
        }
        let (want, skip, t) = (WAKE_BELOW.load(Relaxed), SKIP_US.load(Relaxed), ev_now());
        for _ in 0..2 * self.n {
            let i = self.next_rel;
            if take_freed(i) {
                self.append(i);
                continue;
            }
            if IN_LIST.load(Relaxed) >= want || REFS[i].load(Relaxed) == 0 {
                // enough with the MAC; or `i` is in the MAC's list (a lap), or being given back
                // this moment
                break;
            }
            // (a young one is waited for even with the MAC very short: its reader is about to
            // give it back, and a descriptor passed over stays out until the next lap)
            let age = elapsed(t, HANDED[i].load(Relaxed));
            if age < skip {
                wake_in(skip - age);
                break;
            }
            SKIPPED.fetch_add(1, Relaxed);
            self.set_next((i + 1) % self.n);
        }
    }
}

fn dram(a: u32) -> bool {
    (0x3FFA_E000..0x4000_0000).contains(&a)
}

/// Marks descriptor `i` free (no frame references it any more).
#[ram]
fn set_freed(i: usize) {
    FREED[i / 32].fetch_or(1 << (i % 32), Relaxed);
}

#[ram]
fn is_freed(i: usize) -> bool {
    FREED[i / 32].load(Relaxed) & (1 << (i % 32)) != 0
}

#[ram]
fn take_freed(i: usize) -> bool {
    FREED[i / 32].fetch_and(!(1 << (i % 32)), Relaxed) & (1 << (i % 32)) != 0
}

/// `ic_init`: the receive ring. One contiguous block of internal RAM, so that a frame the MAC
/// writes across descriptors lies in one piece. Kept for the program's life (a later `init`
/// with the same size takes it again): frames the stack still holds may point into it.
#[unsafe(no_mangle)]
unsafe extern "C" fn wDev_Rxbuf_Init(n: u32) -> i32 {
    let ring = ring();
    // the buffer size as the library has it (2212 B with A-MSDU reception)
    unsafe {
        if g_wifi_menuconfig[6] != 0 {
            (pTxRx.add(0x3c4) as *mut u32).write(0x8a4);
        }
    }
    let b = unsafe { (pTxRx.add(0x3c4) as *const u32).read() } as usize;
    let n = match RING_WANT.load(Relaxed) {
        0 => n as usize,
        w => w as usize,
    }
    .clamp(2, MAX_DESC);
    if ring.desc.is_null() || ring.n != n || ring.b != b {
        let desc = unsafe { crate::compat::malloc::malloc_internal(n * 12) } as *mut Desc;
        let buf = unsafe { crate::compat::malloc::malloc_internal(n * b) };
        if desc.is_null() || buf.is_null() || !dram(buf as u32) || !dram(desc as u32) {
            error!("own rx: no internal RAM for {} x {} B", n, b);
            return 0x101;
        }
        ring.desc = desc;
        ring.buf = buf;
        ring.n = n;
        ring.b = b;
    }
    for r in REFS.iter() {
        r.store(0, Relaxed);
    }
    for f in FREED.iter() {
        f.store(0, Relaxed);
    }
    for i in 0..n {
        let d = ring.at(i);
        // SAFETY: our descriptor array; the MAC does not run yet
        unsafe {
            (*d).w0 = (1 << 31) | ((b as u32) << 12) | b as u32;
            (*d).buf = ring.buf.add(i * b);
            (*d).next = if i + 1 < n {
                ring.at(i + 1)
            } else {
                null_mut()
            };
        }
    }
    ring.set_next(0);
    IN_LIST.store(n as u32, Relaxed);
    HELD_SINCE.store(0, Relaxed);
    RING_SIZE.store(n as u32, Relaxed);
    RING_BUF.store(b as u32, Relaxed);
    unsafe {
        let ctrl = &mut *core::ptr::addr_of_mut!(wDevCtrl);
        ctrl.head = ring.at(0);
        ctrl.tail = ring.at(n - 1);
        // (the library's `wDev_Rxbuf_Deinit` would free this; ours does not)
        ctrl.array = ring.desc;
        // byte 48: promiscuous reception off, as the library's init leaves it
        (core::ptr::addr_of_mut!(wDevCtrl) as *mut u8)
            .add(48)
            .write_volatile(0);
        OWN = super::InterfaceType::Station.mac_address();
    }
    reset_tids();
    wake_init();
    ACTIVE.store(true, Relaxed);
    info!("own rx: ring of {} x {} B at {:#x}", n, b, ring.buf as u32);
    0
}

/// `ic_deinit`: the ring stays (see [`wDev_Rxbuf_Init`]); frames waiting for a hole are freed.
#[unsafe(no_mangle)]
unsafe extern "C" fn wDev_Rxbuf_Deinit() {
    ACTIVE.store(false, Relaxed);
    flush_all();
    unsafe {
        let ctrl = &mut *core::ptr::addr_of_mut!(wDevCtrl);
        ctrl.head = null_mut();
        ctrl.array = null_mut();
    }
}

/// The library gives descriptors back (`wDev_DiscardFrame` after its copy; never anything
/// else here): the chain `first..=last`. They go back into the MAC's list in ring order, by
/// [`Ring::release`].
#[unsafe(no_mangle)]
unsafe extern "C" fn wDev_AppendRxBlocks(first: *mut Desc, last: *mut Desc, _count: u16) {
    let ring = ring();
    let mut d = first;
    while !d.is_null() {
        set_freed(ring.index(d));
        if d == last {
            break;
        }
        // SAFETY: a chain of our descriptors
        d = unsafe { (*d).next };
    }
}

/// The receive event of the library's thread (posted by the MAC interrupt,
/// `lmacProcessRxSucData`; `arg` is the MAC time then, which the library keeps with a frame).
#[unsafe(no_mangle)]
#[ram]
unsafe extern "C" fn wdevProcessRxSucDataAll(arg: u32) {
    EVENT_NOW.store(now(), Relaxed);
    let ring = ring();
    if KEY_RESET.swap(false, Relaxed) {
        reset_tids();
    }
    ring.release();
    let margin = rxpace::HOLD_MARGIN.load(Relaxed);
    let cap = DATA_QUEUE_RX_STA.with(|queue| queue.cap());
    let mut processed = false;
    loop {
        // SAFETY: the library's bookkeeping, used by its thread (this one)
        let head = unsafe { (*core::ptr::addr_of!(wDevCtrl)).head };
        if head.is_null() {
            break;
        }
        let last = (reg(RX_LAST) | NULL_DESC) as *mut Desc;
        // the frame's descriptors: up to the one with `eof`
        let (mut d, mut count) = (head, 1u16);
        let complete = loop {
            // SAFETY: a descriptor of the list
            let w0 = unsafe { core::ptr::addr_of!((*d).w0).read_volatile() };
            if w0 & (1 << 30) != 0 {
                break true;
            }
            if d == last {
                break false;
            }
            d = unsafe { (*d).next };
            if d.is_null() {
                break false;
            }
            count += 1;
        };
        if !complete {
            break;
        }
        // backpressure: leave the frame in the ring while the stack's queue is short of room,
        // or the frames alive have reached the queue's capacity — the ring fills and the MAC
        // stops acknowledging
        if margin != 0 && hold_wanted(margin, cap) {
            let t = ev_now();
            let since = HELD_SINCE.load(Relaxed);
            if since == 0 {
                HELD_SINCE.store(t | 1, Relaxed);
                wake_in(rxpace::HOLD_LIMIT_US.load(Relaxed));
                rxpace::HOLDS.fetch_add(1, Relaxed);
                break;
            }
            let limit = rxpace::HOLD_LIMIT_US.load(Relaxed);
            if elapsed(t, since) < limit {
                wake_in(limit - elapsed(t, since));
                break;
            }
            // ran out of time: go on (what does not fit is dropped)
            end_hold(t, true);
        } else if HELD_SINCE.load(Relaxed) != 0 {
            end_hold(ev_now(), false);
        }
        IN_LIST.fetch_sub(u32::from(count), Relaxed);
        RING_LEAST.fetch_min(IN_LIST.load(Relaxed), Relaxed);
        process(ring, head, d, count, arg, cap);
        processed = true;
        ring.release();
        if d == last {
            break;
        }
    }
    reorder_timeouts();
    if processed {
        ring.release();
    }
}

// ---- a timer that wakes the library thread when a hold or a reorder hole runs out of time
// (no frame may arrive meanwhile: a held ring is full, and the MAC then receives nothing)

static mut WAKE_TIMER: crate::sys::include::ets_timer = crate::sys::include::ets_timer {
    next: null_mut(),
    expire: 0,
    period: 0,
    func: None,
    priv_: null_mut(),
};
/// When the armed timer fires (µs, `now()`; 0: not armed).
static WAKE_AT: AtomicU32 = AtomicU32::new(0);

unsafe extern "C" fn wake_cb(_: *mut c_void) {
    WAKE_AT.store(0, Relaxed);
    // posts the receive event with the MAC time, as the interrupt does
    unsafe { lmacProcessRxSucData() };
}

fn wake_init() {
    let t = core::ptr::addr_of_mut!(WAKE_TIMER);
    // SAFETY: our timer, set up once before the receive path runs
    if unsafe { (*t).priv_.is_null() } {
        crate::compat::timer_compat::compat_timer_setfn(t, wake_cb, null_mut());
    }
}

/// Wakes the library thread `us` from now, unless it is already woken earlier.
fn wake_in(us: u32) {
    let t = core::ptr::addr_of_mut!(WAKE_TIMER);
    // SAFETY: set up by `wake_init`
    if unsafe { (*t).priv_.is_null() } {
        return;
    }
    let now = ev_now();
    let at = now.wrapping_add(us) | 1;
    let armed = WAKE_AT.load(Relaxed);
    if armed != 0 && (armed.wrapping_sub(now) as i32) > 0 && (armed.wrapping_sub(at) as i32) <= 0 {
        return;
    }
    WAKE_AT.store(at, Relaxed);
    crate::compat::timer_compat::compat_timer_arm_us(t, us.max(100), false);
}

/// Hold the ring? (as `rxpace` holds the library's thread when the WiFi library's receive path
/// is used)
fn hold_wanted(margin: usize, cap: usize) -> bool {
    rx_room() < margin || RX_HELD.load(Relaxed) >= cap
}

fn end_hold(t: u32, fallback: bool) {
    let since = HELD_SINCE.swap(0, Relaxed);
    if since == 0 {
        return;
    }
    let us = elapsed(t, since);
    rxpace::HOLD_US_TOTAL.fetch_add(us, Relaxed);
    rxpace::HOLD_US_MAX.fetch_max(us, Relaxed);
    if fallback {
        rxpace::HOLD_FALLBACKS.fetch_add(1, Relaxed);
    }
}

/// A frame was given back: if a hold no longer needs to go on (or has run out of time), or
/// freed descriptors wait while the MAC runs short, the library's thread is woken.
#[ram]
pub(crate) fn consumed() {
    if !active() {
        return;
    }
    let since = HELD_SINCE.load(Relaxed);
    let wake = (since != 0
        && (rx_room() >= rxpace::HOLD_MARGIN.load(Relaxed)
            || elapsed(now(), since) >= rxpace::HOLD_LIMIT_US.load(Relaxed)))
        || IN_LIST.load(Relaxed) < WAKE_BELOW.load(Relaxed)
            && (SKIP_US.load(Relaxed) == 0 || is_freed(NEXT_REL.load(Relaxed) as usize));
    if wake {
        WAKES.fetch_add(1, Relaxed);
        // posts the receive event with the MAC time, as the interrupt does
        unsafe { lmacProcessRxSucData() };
    }
}

// ---- one PPDU

/// The bytes of a PPDU: its descriptors' buffers, in list order.
struct Stream {
    segs: [(*mut u8, usize); 16],
    first: [usize; 16],
    n: usize,
    len: usize,
}

impl Stream {
    /// Where stream offset `o` lies: (segment, offset in it).
    #[ram]
    fn find(&self, o: usize) -> Option<(usize, usize)> {
        let mut base = 0;
        for s in 0..self.n {
            if o < base + self.segs[s].1 {
                return Some((s, o - base));
            }
            base += self.segs[s].1;
        }
        None
    }

    /// `[o, o + n)` if it lies in one segment (nearly always: the read is then a word access).
    #[ram]
    fn at(&self, o: usize, n: usize) -> Option<*mut u8> {
        // (the common case: the whole PPDU in the first segment)
        if o + n <= self.segs[0].1 {
            // SAFETY: inside segment 0
            return Some(unsafe { self.segs[0].0.add(o) });
        }
        let (s, k) = self.find(o)?;
        // SAFETY: inside segment s
        (k + n <= self.segs[s].1).then(|| unsafe { self.segs[s].0.add(k) })
    }

    #[ram]
    fn byte(&self, o: usize) -> u8 {
        match self.at(o, 1) {
            // SAFETY: inside a segment
            Some(p) => unsafe { *p },
            None => 0,
        }
    }

    #[ram]
    fn u16(&self, o: usize) -> u16 {
        match self.at(o, 2) {
            // SAFETY: two bytes inside a segment
            Some(p) => unsafe { (p as *const u16).read_unaligned() },
            None => u16::from_le_bytes([self.byte(o), self.byte(o + 1)]),
        }
    }

    #[ram]
    fn u32(&self, o: usize) -> u32 {
        match self.at(o, 4) {
            // SAFETY: four bytes inside a segment
            Some(p) => unsafe { (p as *const u32).read_unaligned() },
            None => u32::from_le_bytes([
                self.byte(o),
                self.byte(o + 1),
                self.byte(o + 2),
                self.byte(o + 3),
            ]),
        }
    }

    /// The six bytes at `o` as (low word, high half-word): a MAC address compared by words.
    #[ram]
    fn mac(&self, o: usize) -> (u32, u16) {
        (self.u32(o), self.u16(o + 4))
    }

    /// `[o, o + len)` as one piece of memory, if it is one: (pointer, first segment, segments).
    #[ram]
    fn piece(&self, o: usize, len: usize) -> Option<(*mut u8, usize, usize)> {
        let (s0, k0) = self.find(o)?;
        let (s1, _) = self.find(o + len - 1)?;
        for s in s0..s1 {
            // SAFETY: pointer arithmetic on our buffers
            if unsafe { self.segs[s].0.add(self.segs[s].1) } != self.segs[s + 1].0 {
                return None;
            }
        }
        // SAFETY: inside segment s0
        Some((unsafe { self.segs[s0].0.add(k0) }, s0, s1 - s0 + 1))
    }

    fn copy_out(&self, o: usize, dst: &mut [u8]) {
        let Some((mut s, mut k)) = self.find(o) else {
            return;
        };
        let mut done = 0;
        while done < dst.len() && s < self.n {
            let n = (self.segs[s].1 - k).min(dst.len() - done);
            // SAFETY: inside segment s
            unsafe {
                core::ptr::copy_nonoverlapping(self.segs[s].0.add(k), dst.as_mut_ptr().add(done), n)
            };
            done += n;
            s += 1;
            k = 0;
        }
    }

    #[ram]
    fn write_u16(&self, o: usize, v: u16) {
        for (k, b) in v.to_le_bytes().into_iter().enumerate() {
            if let Some(p) = self.at(o + k, 1) {
                // SAFETY: inside a segment of our buffers
                unsafe { *p = b };
            }
        }
    }

    #[ram]
    fn write_u32(&self, o: usize, v: u32) {
        match self.at(o, 4) {
            // SAFETY: four bytes inside a segment of our buffers
            Some(p) => unsafe { (p as *mut u32).write_unaligned(v) },
            None => {
                self.write_u16(o, v as u16);
                self.write_u16(o + 2, (v >> 16) as u16);
            }
        }
    }
}

/// Our address and the access point's, as (low word, high half-word).
fn own_mac() -> (u32, u16) {
    // SAFETY: written at ring init (this thread reads)
    let a = unsafe { OWN };
    (
        u32::from_le_bytes([a[0], a[1], a[2], a[3]]),
        u16::from_le_bytes([a[4], a[5]]),
    )
}

fn peer_mac() -> (u32, u16) {
    // SAFETY: written at key install (a byte copy; this thread reads)
    let a = unsafe { PEER };
    (
        u32::from_le_bytes([a[0], a[1], a[2], a[3]]),
        u16::from_le_bytes([a[4], a[5]]),
    )
}

#[ram]
fn process(ring: &mut Ring, head: *mut Desc, eof: *mut Desc, count: u16, arg: u32, cap: usize) {
    // SAFETY: the frame's descriptors, finished by the MAC
    let rx = unsafe { (*head).buf };
    let w1 = unsafe { (rx.add(4) as *const u32).read() };
    let promisc = unsafe {
        (core::ptr::addr_of!(wDevCtrl) as *const u8)
            .add(48)
            .read_volatile()
    };
    let csi = unsafe { wdev_csi_len_align(rx) };
    // nothing special on (sniffer, CSI)
    let plain = promisc == 0 && csi == 0 && usize::from(count) <= 16;
    if !plain {
        slow(ring, head, eof, count, arg);
        return;
    }
    // the stream of the PPDU
    let mut st = Stream {
        segs: [(null_mut(), 0); 16],
        first: [0; 16],
        n: 0,
        len: 0,
    };
    let mut d = head;
    loop {
        // SAFETY: the chain head..=eof
        let (w, buf) = unsafe { (core::ptr::addr_of!((*d).w0).read_volatile(), (*d).buf) };
        let len = ((w >> 12) & 0xfff) as usize;
        st.segs[st.n] = (buf, len);
        st.first[st.n] = ring.index(d);
        st.n += 1;
        st.len += len;
        if d == eof {
            break;
        }
        d = unsafe { (*d).next };
    }
    let (own, peer) = (own_mac(), peer_mac());
    let agg = w1 & (1 << 27) != 0;
    // (bit 28 of word 0 of the receive control, the MAC's address filter for the station's
    // interface, is not relied on: the addresses of every MPDU are checked below)
    #[cfg(feature = "station-trace")]
    count_retries(&st, agg, own);
    if !agg {
        // one MPDU at 28; word 6 is its header (length incl. MIC and FCS, state in byte 3)
        let hdr = st.u32(24);
        if !mpdu_is_ours(&st, 28, hdr, own, peer) {
            peek_control(&st, 28, hdr);
            gap_if_data(&st, 28);
            slow(ring, head, eof, count, arg);
            return;
        }
    }
    // SAFETY: the library's bookkeeping, used by its thread (this one): the frame leaves the list
    unsafe {
        let ctrl = &mut *core::ptr::addr_of_mut!(wDevCtrl);
        ctrl.head = (*eof).next;
        (*eof).next = null_mut();
    }
    let mut refs = [0u8; 16];
    let mut out: [Option<Rx>; 16] = [const { None }; 16];
    let mut outs = 0;
    // subframes: [header][MPDU], each padded to 4 bytes; the first header is word 6
    let mut o = 24;
    let mut ppdu_trc = false;
    #[cfg(feature = "station-trace")]
    if agg {
        AMPDUS.fetch_add(1, Relaxed);
    }
    while o + 4 + 24 <= st.len {
        let hdr = st.u32(o);
        let sig_len = (hdr & 0xfff) as usize;
        if sig_len < 28 || sig_len > 1599 {
            break;
        }
        let prot = st.u16(o + 4) & 0x4000 != 0;
        // what the MAC stored: header word and MPDU without FCS (and without MIC if it decrypted)
        let stored = sig_len - if prot { 8 } else { 0 };
        if o + stored > st.len {
            break;
        }
        if !ppdu_trc {
            ppdu_trc = true;
            // the library's per-frame bookkeeping for a data PPDU from the access point
            unsafe {
                let ta = core::ptr::addr_of!(PEER).cast::<u8>();
                let trc = rc_get_trc(0, ta);
                if !trc.is_null() {
                    rcUpdateRxDone(trc, rx);
                }
            }
        }
        if mpdu_is_ours(&st, o + 4, hdr, own, peer) {
            if let Some(f) = take(&st, o, hdr, cap, &mut refs) {
                if outs < out.len() {
                    out[outs] = Some(f);
                    outs += 1;
                }
            }
        } else if agg {
            gap_if_data(&st, o + 4);
            slow_sub(&st, rx, o, hdr, arg);
        }
        o += (stored + 3) & !3;
        if !agg {
            break;
        }
    }
    // descriptors no frame holds are free; the others when their frames are given back
    // (the frames are not visible to anybody before `reorder` below)
    let t = ev_now();
    for s in 0..st.n {
        HANDED[st.first[s]].store(t, Relaxed);
        REFS[st.first[s]].store(u32::from(refs[s]), Relaxed);
        if refs[s] == 0 {
            set_freed(st.first[s]);
        }
    }
    for f in out.iter_mut().take(outs) {
        if let Some(f) = f.take() {
            reorder(f);
        }
    }
}

/// Data frames to us that the access point sent again (retry bit), in every subframe of the
/// PPDU (bring-up: `station-trace`; a pass over every PPDU's subframes only to count).
#[cfg(feature = "station-trace")]
fn count_retries(st: &Stream, agg: bool, own: (u32, u16)) {
    let mut o = 24;
    while o + 4 + 24 <= st.len {
        let hdr = st.u32(o);
        let sig_len = (hdr & 0xfff) as usize;
        if sig_len < 28 || sig_len > 1599 {
            break;
        }
        let fc = st.u16(o + 4);
        if fc & 0x000c == 0x0008 && st.mac(o + 8) == own {
            DATA_SEEN.fetch_add(1, Relaxed);
            if fc & 0x0800 != 0 {
                RETRIES.fetch_add(1, Relaxed);
            }
        }
        o += (sig_len - if fc & 0x4000 != 0 { 8 } else { 0 } + 3) & !3;
        if !agg {
            break;
        }
    }
}

/// The library's path for a whole PPDU (it copies, then gives the descriptors back through
/// [`wDev_AppendRxBlocks`]).
fn slow(_ring: &mut Ring, _head: *mut Desc, eof: *mut Desc, count: u16, arg: u32) {
    SLOW.fetch_add(1, Relaxed);
    // SAFETY: the library's own function for the frame at the list's head
    unsafe { wDev_ProcessRxSucData(eof, count, arg) };
}

/// A subframe of an A-MPDU that is not for the fast path (EAPOL, say): copied into a buffer
/// of the library and queued for its thread, as `wDev_IndicateAmpdu` does it.
fn slow_sub(st: &Stream, rx: *const u8, o: usize, hdr: u32, arg: u32) {
    let sig_len = (hdr & 0xfff) as usize;
    let prot = st.u16(o + 4) & 0x4000 != 0;
    let stored = sig_len - if prot { 8 } else { 0 };
    if hdr >> 24 != 0 {
        // received with an error (the library drops these as well, or reports a MIC failure
        // of TKIP, which a CCMP network does not use)
        ERRORS.fetch_add(1, Relaxed);
        return;
    }
    SLOW_SUB.fetch_add(1, Relaxed);
    // SAFETY: the library's allocator and buffer layout (`esf_buf`: +4 its descriptor, whose
    // +4 is the buffer; +44 the receive info), as `wDev_IndicateAmpdu` fills them
    unsafe {
        let eb = esf_buf_alloc(0, 7, ((sig_len + 28) & 0xfff) as u32);
        if eb.is_null() {
            return;
        }
        let edesc = *(eb.cast::<u8>().add(4) as *const *mut Desc);
        let dst = (*edesc).buf;
        core::ptr::copy_nonoverlapping(rx, dst, 24);
        let dst = core::slice::from_raw_parts_mut(dst.add(24), stored);
        st.copy_out(o, dst);
        let info = *(eb.cast::<u8>().add(44) as *const *mut u8);
        (info.add(4) as *mut u32).write(arg);
        let ctrl = core::ptr::addr_of!(wDevCtrl) as *const u8;
        *info.add(8) = *ctrl.add(44);
        *info.add(9) = *ctrl.add(45);
        let w = info as *mut u32;
        w.write(w.read() | 16);
        let rxw0 = (rx as *const u32).read();
        if rxw0 & 0x7000_0000 != 0 {
            lmacRxDone(eb);
        } else {
            esf_buf_recycle(eb);
        }
    }
}

/// Is the MPDU at stream offset `m` (header word `hdr`) a frame for the fast path: CCMP data
/// from the access point to us, decrypted by the MAC without error, one TID, not fragmented,
/// not an A-MSDU, LLC/SNAP, not EAPOL?
#[ram]
fn mpdu_is_ours(st: &Stream, m: usize, hdr: u32, own: (u32, u16), peer: (u32, u16)) -> bool {
    if hdr >> 24 != 0 {
        return false;
    }
    let fc = st.u16(m);
    // data (type 2), from DS only, protected, no more-fragments
    if fc & 0x000c != 0x0008 || (fc >> 8) & 0x03 != 0x02 || fc & 0x4000 == 0 || fc & 0x0400 != 0 {
        return false;
    }
    let subtype = (fc >> 4) & 0xf;
    // data or QoS data (no null functions)
    if subtype != 0 && subtype != 8 {
        return false;
    }
    let qos = subtype == 8;
    let mut hl = 24;
    if qos {
        let qc = st.u16(m + 24);
        if qc & 0x80 != 0 || qc & 0xf > 7 {
            return false;
        }
        hl = if fc & 0x8000 != 0 { 30 } else { 26 };
    }
    if st.u16(m + 22) & 0xf != 0 || st.mac(m + 4) != own || st.mac(m + 10) != peer {
        return false;
    }
    // CCMP header with the extended IV, key 0
    let kb = st.byte(m + hl + 3);
    if kb & 0x20 == 0 || kb >> 6 != 0 {
        return false;
    }
    let sig_len = (hdr & 0xfff) as usize;
    let llc = m + hl + 8;
    // the stored MPDU without MIC and FCS ends at m + sig_len - 12
    if llc + 8 > m + sig_len - 12 {
        return false;
    }
    // AA AA 03 00 00 00, and a type that is not EAPOL (88 8E)
    st.u32(llc) == 0x0003_aaaa && st.u16(llc + 4) == 0 && st.u16(llc + 6) != 0x8e88
}

/// A frame for the stack.
struct Rx {
    ptr: *mut u8,
    len: u16,
    /// `eb` of its `PacketBuffer`: the descriptors it holds (see [`tag`]), or null (a copy).
    eb: *mut c_void,
    tid: u8,
    sn: u16,
    pn: u64,
    retry: bool,
}

/// `eb` of a frame in the ring: bit 0 set, bits 1..8 its first descriptor, 9..12 their number - 1.
fn tag(first: usize, n: usize) -> *mut c_void {
    (1 | (first << 1) | ((n - 1) << 9)) as *mut c_void
}

/// Is `eb` a frame of ours (in the ring)?
#[ram]
pub(crate) fn is_ours(eb: *mut c_void) -> bool {
    eb as usize & 1 != 0
}

/// Takes the MPDU of the subframe at `o`: Ethernet header written in place, a pointer into the
/// ring (its descriptors counted in `refs`) or a copy into a block of the internal heap (not in
/// one piece, or the MAC short of descriptors: [`COPY_BELOW`]). Counted as a frame
/// alive (`RX_HELD`); when those have reached the queue's capacity (a hold ran out of time) it is
/// dropped — the last resort — and only its place in the reorder window is kept.
#[ram]
fn take(st: &Stream, o: usize, hdr: u32, cap: usize, refs: &mut [u8; 16]) -> Option<Rx> {
    let m = o + 4;
    let sig_len = (hdr & 0xfff) as usize;
    let fc = st.u16(m);
    let qos = (fc >> 4) & 0x8 != 0;
    let hl = if qos {
        if fc & 0x8000 != 0 { 30 } else { 26 }
    } else {
        24
    };
    let tid = if qos { (st.u16(m + 24) & 0x7) as u8 } else { 8 };
    let sn = st.u16(m + 22) >> 4;
    let retry = fc & 0x0800 != 0;
    let c = m + hl;
    // the library's power-save bookkeeping for a data frame (`ppRxProtoProc`)
    if let (Some(ta), Some(ra)) = (st.at(m + 10, 6), st.at(m + 4, 6)) {
        unsafe { pm_on_data_rx(ta, 0, ra, u32::from((fc >> 8) as u8)) };
    }
    if RX_HELD.load(Relaxed) >= cap {
        DROPPED.fetch_add(1, Relaxed);
        RX_QUEUE_DROPPED.fetch_add(1, Relaxed);
        return Some(Rx {
            ptr: null_mut(),
            len: 0,
            eb: null_mut(),
            tid,
            sn,
            pn: 0,
            retry,
        });
    }
    let pn = u64::from(st.u16(c)) | u64::from(st.u32(c + 4)) << 16;
    // the Ethernet header goes over the end of the CCMP header and the LLC/SNAP header:
    // destination (address 1), source (address 3), the SNAP type, read before writing
    let (d0, d1) = st.mac(m + 4);
    let (s0, s1) = st.mac(m + 16);
    let typ = st.u16(c + 8 + 6);
    let start = c + 8 + 8 - 14;
    st.write_u32(start, d0);
    st.write_u16(start + 4, d1);
    st.write_u16(start + 6, s0 as u16);
    st.write_u16(start + 8, (s0 >> 16) as u16);
    st.write_u16(start + 10, s1);
    st.write_u16(start + 12, typ);
    let end = m + sig_len - 12;
    let len = end - start;
    let short = IN_LIST.load(Relaxed) < COPY_BELOW.load(Relaxed);
    let piece = if short { None } else { st.piece(start, len) };
    let (ptr, eb) = match piece {
        Some((p, s0, ns)) => {
            for r in refs.iter_mut().skip(s0).take(ns) {
                *r += 1;
            }
            (p, tag(st.first[s0], ns))
        }
        None => {
            // (the reserve: dropped, as without a block, rather than taking the heap that low)
            // SAFETY: a query of the allocator
            let free = unsafe { crate::compat::malloc::get_free_internal_heap_size() };
            let reserved = free < COPY_RESERVE.load(Relaxed) as usize + len;
            // SAFETY: the internal heap, as the library's own receive buffers
            let p = if reserved {
                null_mut()
            } else {
                unsafe { crate::compat::malloc::malloc_internal(len) }
            };
            if p.is_null() {
                // dropped, its place kept in the reorder window (TCP asks for it again)
                if reserved {
                    RESERVE_DROPS.fetch_add(1, Relaxed);
                } else {
                    NO_MEM.fetch_add(1, Relaxed);
                }
                return Some(Rx {
                    ptr: null_mut(),
                    len: 0,
                    eb: null_mut(),
                    tid,
                    sn,
                    pn: 0,
                    retry,
                });
            }
            COPIED.fetch_add(1, Relaxed);
            if short {
                #[cfg(feature = "station-trace")]
                COPIED_SHORT.fetch_add(1, Relaxed);
            } else if st.first[..st.n].contains(&(ring().n - 1)) && st.first[..st.n].contains(&0) {
                COPIED_WRAP.fetch_add(1, Relaxed);
            }
            // SAFETY: a block of `len` bytes, ours until the frame is given back
            let dst = unsafe { core::slice::from_raw_parts_mut(p, len) };
            st.copy_out(start, dst);
            (p, (1 | COPY_TAG) as *mut c_void)
        }
    };
    let held = RX_HELD.fetch_add(1, Relaxed) + 1;
    RX_QUEUE_PEAK.fetch_max(held, Relaxed);
    Some(Rx {
        ptr,
        len: len as u16,
        eb,
        tid,
        sn,
        pn,
        retry,
    })
}

/// `eb` of a frame copied into a heap block: [`tag`]'s bit 0 and this bit.
const COPY_TAG: usize = 1 << 13;

/// A frame of ours is given back (`rx_release`): its descriptors may go back into the ring, or
/// its copy's block goes back to the heap. No lock of ours: the frame may be given back on
/// either core.
#[ram]
pub(crate) fn free(buffer: *mut c_void, eb: *mut c_void) {
    let t = eb as usize;
    if t & COPY_TAG != 0 {
        // SAFETY: the block `take` allocated for this frame
        unsafe { crate::compat::malloc::free(buffer.cast()) };
        return;
    }
    let first = (t >> 1) & 0xff;
    let n = ((t >> 9) & 0xf) + 1;
    let ring_n = ring().n;
    for k in 0..n {
        let i = (first + k) % ring_n;
        if REFS[i].fetch_sub(1, Relaxed) == 1 {
            set_freed(i);
        }
    }
}

// ---- block-ack reordering and the replay check, per TID (8: frames without QoS)

const WIN: usize = 64;

struct Tid {
    init: bool,
    head: u16,
    held: u8,
    since: u32,
    last_pn: u64,
    pn_known: bool,
    last_sn: u16,
    /// Frames in a row that were behind the window.
    behind: u8,
    slots: [Option<Rx>; WIN],
}

static mut TIDS: [Option<alloc::boxed::Box<Tid>>; 9] = [const { None }; 9];

fn tids() -> &'static mut [Option<alloc::boxed::Box<Tid>>; 9] {
    // SAFETY: used by the library thread only
    unsafe { &mut *core::ptr::addr_of_mut!(TIDS) }
}

fn tid_state(t: usize) -> Option<&'static mut Tid> {
    let slot = &mut tids()[t];
    if slot.is_none() {
        *slot = Some(alloc::boxed::Box::new(Tid {
            init: false,
            head: 0,
            held: 0,
            since: 0,
            last_pn: 0,
            // with a key installed the counter starts at 0; before, the first frame sets it
            pn_known: KEYS.load(Relaxed) != 0,
            last_sn: 0xffff,
            behind: 0,
            slots: [const { None }; WIN],
        }));
    }
    slot.as_deref_mut()
}

/// A new key or association: windows start again, replay counters at 0.
fn reset_tids() {
    flush_all();
    for t in tids().iter_mut().flatten() {
        t.init = false;
        t.last_pn = 0;
        t.pn_known = KEYS.load(Relaxed) != 0;
        t.last_sn = 0xffff;
    }
}

/// Frames waiting in the reorder windows, all TIDs (the library thread's: a receive event with
/// none skips the windows' timeouts).
static REORDER_HELD: AtomicU32 = AtomicU32::new(0);

/// Frees every frame waiting for a hole.
fn flush_all() {
    REORDER_HELD.store(0, Relaxed);
    for t in tids().iter_mut().flatten() {
        for s in t.slots.iter_mut() {
            if let Some(f) = s.take() {
                drop_rx(f);
            }
        }
        t.held = 0;
    }
}

fn drop_rx(f: Rx) {
    if f.ptr.is_null() {
        // a placeholder (`gap_if_data`)
        return;
    }
    // a PacketBuffer frees its descriptors or its pool slot
    drop(PacketBuffer {
        buffer: f.ptr.cast(),
        len: f.len,
        eb: f.eb,
        counted: true,
    });
}

#[ram]
fn reorder(f: Rx) {
    let Some(t) = tid_state(usize::from(f.tid)) else {
        drop_rx(f);
        return;
    };
    if f.tid == 8 {
        // no QoS: no block-ack session; a retry of the last frame is a duplicate
        if f.retry && f.sn == t.last_sn {
            DUPLICATES.fetch_add(1, Relaxed);
            drop_rx(f);
            return;
        }
        t.last_sn = f.sn;
        deliver(t, f);
        return;
    }
    if !t.init {
        t.init = true;
        t.head = f.sn;
    }
    let mut d = usize::from(f.sn.wrapping_sub(t.head) & 0xfff);
    if d >= 2048 && t.behind as usize + 1 >= WIN {
        // a window's worth in a row behind it: the access point's sequence went on without
        // this window (frames of the TID took the library's path for a while — `ownrx off` —
        // or a block-ack session restarted unseen); start again here rather than drop the TID's
        // frames for good (the replay check still holds them to rising packet numbers)
        RESYNCS.fetch_add(1, Relaxed);
        advance(t, f.sn);
        t.behind = 0;
        d = 0;
    }
    if d >= 2048 {
        // behind the window: seen or given up
        t.behind = t.behind.saturating_add(1);
        LATE.fetch_add(1, Relaxed);
        drop_rx(f);
        return;
    }
    t.behind = 0;
    if d >= WIN {
        // beyond the window: it moves so that this frame is its last
        let to = f.sn.wrapping_sub(WIN as u16 - 1) & 0xfff;
        advance(t, to);
    }
    let i = usize::from(f.sn) % WIN;
    if t.slots[i].is_some() {
        DUPLICATES.fetch_add(1, Relaxed);
        drop_rx(f);
        return;
    }
    if f.sn != t.head {
        REORDERED.fetch_add(1, Relaxed);
        if t.held == 0 {
            t.since = ev_now() | 1;
        }
        t.held += 1;
        REORDER_HELD.fetch_add(1, Relaxed);
        t.slots[i] = Some(f);
        return;
    }
    t.slots[i] = Some(f);
    t.held += 1;
    REORDER_HELD.fetch_add(1, Relaxed);
    drain(t);
}

/// Hands up the frames from the window's start that have arrived.
#[ram]
fn drain(t: &mut Tid) {
    loop {
        let i = usize::from(t.head) % WIN;
        let Some(f) = t.slots[i].take() else { break };
        t.held -= 1;
        REORDER_HELD.fetch_sub(1, Relaxed);
        t.head = (t.head + 1) & 0xfff;
        deliver(t, f);
    }
    if t.held != 0 {
        t.since = ev_now() | 1;
    }
}

/// Moves the window's start to `to`: what has arrived before it is handed up, holes are given up.
#[ram]
fn advance(t: &mut Tid, to: u16) {
    while t.head != to {
        let i = usize::from(t.head) % WIN;
        if let Some(f) = t.slots[i].take() {
            t.held -= 1;
            REORDER_HELD.fetch_sub(1, Relaxed);
            deliver(t, f);
        }
        t.head = (t.head + 1) & 0xfff;
    }
    drain(t);
}

fn reorder_timeouts() {
    let limit = REORDER_TIMEOUT_US.load(Relaxed);
    if REORDER_HELD.load(Relaxed) == 0 {
        return;
    }
    let tnow = ev_now();
    for t in tids().iter_mut().flatten() {
        if t.held != 0 && elapsed(tnow, t.since) >= limit {
            REORDER_TIMEOUTS.fetch_add(1, Relaxed);
            // skip to the next frame that has arrived
            let mut to = t.head;
            for _ in 0..WIN {
                if t.slots[usize::from(to) % WIN].is_some() {
                    break;
                }
                to = (to + 1) & 0xfff;
            }
            advance(t, to);
        }
    }
    // a hole still open: wake up when it runs out, even if no frame comes
    for t in tids().iter().flatten() {
        if t.held != 0 {
            let el = elapsed(tnow, t.since);
            wake_in(limit.saturating_sub(el));
        }
    }
}

/// In order: the replay check, then into the stack's queue.
#[ram]
fn deliver(t: &mut Tid, f: Rx) {
    if f.ptr.is_null() {
        // the place of a frame the library took: nothing to hand up
        return;
    }
    if t.pn_known && f.pn <= t.last_pn {
        REPLAYS.fetch_add(1, Relaxed);
        drop_rx(f);
        return;
    }
    t.last_pn = f.pn;
    t.pn_known = true;
    #[cfg(feature = "station-trace")]
    FRAMES.fetch_add(1, Relaxed);
    let packet = PacketBuffer {
        buffer: f.ptr.cast(),
        len: f.len,
        eb: f.eb,
        counted: true,
    };
    #[cfg(feature = "station-trace")]
    super::rxhold::rx_frame(
        // SAFETY: the frame, valid until its PacketBuffer is dropped
        unsafe { core::slice::from_raw_parts(f.ptr, usize::from(f.len)) },
    );
    if let Err(p) = DATA_QUEUE_RX_STA.with(|queue| queue.push_back(packet)) {
        RX_QUEUE_DROPPED.fetch_add(1, Relaxed);
        drop(p);
    }
}

/// A QoS data frame of the access point that goes to the library (EAPOL, an error, …) still
/// takes its sequence number in our window of its TID: a placeholder fills it, else the
/// window would wait for it until the reorder timeout.
fn gap_if_data(st: &Stream, m: usize) {
    let fc = st.u16(m);
    if fc & 0x00fc != 0x0088 || (fc >> 8) & 0x03 != 0x02 {
        return;
    }
    let mut ta = [0u8; 6];
    st.copy_out(m + 10, &mut ta);
    // SAFETY: written at key install (this thread reads)
    // (to us only: frames to a group address count in a sequence of their own)
    if ta != unsafe { PEER } || st.mac(m + 4) != own_mac() {
        return;
    }
    SLOW_DATA.fetch_add(1, Relaxed);
    let tid = st.u16(m + 24) & 0xf;
    if tid > 7 {
        return;
    }
    reorder(Rx {
        ptr: null_mut(),
        len: 0,
        eb: null_mut(),
        tid: tid as u8,
        sn: st.u16(m + 22) >> 4,
        pn: 0,
        retry: fc & 0x0800 != 0,
    });
}

/// A frame for the library: if it is the access point's block-ack request or ADDBA request,
/// our window of its TID moves as the library's does.
fn peek_control(st: &Stream, m: usize, hdr: u32) {
    if hdr >> 24 != 0 {
        return;
    }
    let fc = st.u16(m);
    let mut ta = [0u8; 6];
    st.copy_out(m + 10, &mut ta);
    // SAFETY: written at key install (this thread reads)
    if ta != unsafe { PEER } || st.mac(m + 4) != own_mac() {
        return;
    }
    if fc & 0x00fc == 0x0084 {
        BARS_SEEN.fetch_add(1, Relaxed);
        // BlockAckReq: control (2 bytes, TID in bits 12..15), starting sequence (bits 4..15)
        let tid = usize::from(st.u16(m + 16) >> 12);
        let ssn = st.u16(m + 18) >> 4;
        if tid < 8 {
            if let Some(t) = tid_state(tid) {
                if t.init {
                    let d = ssn.wrapping_sub(t.head) & 0xfff;
                    if d != 0 && d < 2048 {
                        BARS.fetch_add(1, Relaxed);
                        advance(t, ssn);
                    }
                }
            }
        }
    } else if fc & 0x40fc == 0x00d0 && st.byte(m + 24) == 3 && st.byte(m + 25) == 0 {
        // ADDBA request: parameters (TID in bits 2..5), timeout, starting sequence
        let tid = usize::from((st.u16(m + 27) >> 2) & 0xf);
        let ssn = st.u16(m + 31) >> 4;
        if tid < 8 {
            if let Some(t) = tid_state(tid) {
                if t.init {
                    advance(t, ssn);
                }
                t.init = true;
                t.head = ssn;
            }
        }
    }
}

/// The supplicant installs a key (wrapper of the library's function, `blobpatch.rs`). A
/// pairwise key starts the replay counters and reorder windows again, and names the access
/// point whose frames the fast path takes.
#[unsafe(no_mangle)]
unsafe extern "C" fn esp_wifi_set_sta_key_internal(
    alg: i32,
    addr: *const u8,
    key_idx: i32,
    set_tx: i32,
    seq: *const u8,
    seq_len: usize,
    key: *const u8,
    key_len: usize,
    key_flag: u32,
) -> i32 {
    // wpa_supplicant's KEY_FLAG_PAIRWISE
    if key_flag & 0x20 != 0 && !addr.is_null() {
        unsafe {
            core::ptr::copy_nonoverlapping(addr, core::ptr::addr_of_mut!(PEER).cast(), 6);
        }
        KEYS.fetch_add(1, Relaxed);
        KEY_RESET.store(true, Relaxed);
    }
    unsafe {
        blb_wifi_set_sta_key_internal(
            alg, addr, key_idx, set_tx, seq, seq_len, key, key_len, key_flag,
        )
    }
}

/// How many counters [`counters`] has.
pub const COUNTERS: usize = 30;
/// Counters from this index on are levels (the ring's state), not counts.
pub const LEVELS_FROM: usize = 26;

/// The counters, by name (for a console or a heartbeat line).
pub fn counters() -> [(&'static str, u32); COUNTERS] {
    [
        ("frames", FRAMES.load(Relaxed)),
        ("copied", COPIED.load(Relaxed)),
        ("dropped", DROPPED.load(Relaxed)),
        ("no_mem", NO_MEM.load(Relaxed)),
        ("reserve_drops", RESERVE_DROPS.load(Relaxed)),
        ("copied_short", COPIED_SHORT.load(Relaxed)),
        ("slow", SLOW.load(Relaxed)),
        ("slow_sub", SLOW_SUB.load(Relaxed)),
        ("slow_data", SLOW_DATA.load(Relaxed)),
        ("errors", ERRORS.load(Relaxed)),
        ("ampdus", AMPDUS.load(Relaxed)),
        ("reordered", REORDERED.load(Relaxed)),
        ("reorder_timeouts", REORDER_TIMEOUTS.load(Relaxed)),
        ("duplicates", DUPLICATES.load(Relaxed)),
        ("late", LATE.load(Relaxed)),
        ("resyncs", RESYNCS.load(Relaxed)),
        ("replays", REPLAYS.load(Relaxed)),
        ("bars_seen", BARS_SEEN.load(Relaxed)),
        ("bars", BARS.load(Relaxed)),
        ("keys", KEYS.load(Relaxed)),
        ("data_seen", DATA_SEEN.load(Relaxed)),
        ("retries", RETRIES.load(Relaxed)),
        ("mac_dry", MAC_DRY.load(Relaxed)),
        ("copied_wrap", COPIED_WRAP.load(Relaxed)),
        ("skipped", SKIPPED.load(Relaxed)),
        ("wakes", WAKES.load(Relaxed)),
        ("in_list", IN_LIST.load(Relaxed)),
        ("ring_least", RING_LEAST.load(Relaxed)),
        ("ring", RING_SIZE.load(Relaxed)),
        ("buf", RING_BUF.load(Relaxed)),
    ]
}
