//! Screenshots across the cores.
//!
//! The framebuffer lives in PSRAM and belongs to the APP core (the UI task draws into it). The
//! shell that reads `/dev/screen.*` runs on the PRO core. ARCHITECTURE §5a rule 5 forbids
//! sharing a PSRAM object between the cores, so `freeze` copies the frame: a small task on the
//! APP core reads the framebuffer a few rows at a time into a buffer in internal RAM, the PRO
//! core copies each batch into a snapshot of its own. Both sides spin for the few milliseconds
//! this takes; the PRO side gives up after half a second (a black screenshot, logged).
//!
//! The APP-core task runs between polls of the UI task, so it always sees a completely
//! rendered frame.
use alloc::vec::Vec;
use core::cell::{Cell, RefCell, UnsafeCell};
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering::*};

use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::{Duration, Instant};
use station::platform::Screen;

/// Bytes per hand-over: four rows of 480 pixels, fewer of a wider screen.
const XFER_BYTES: usize = 4 * 480 * 2;

/// Rows per hand-over of a screen `w` pixels wide (a board without a screen has none).
const fn batch(w: usize) -> usize {
    if w == 0 { 1 } else { XFER_BYTES / (w * 2) }
}

/// Where the framebuffer is (set once by the board; wire byte order, 2 bytes per pixel).
static FRAME: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
static FRAME_W: AtomicU32 = AtomicU32::new(0);
static FRAME_H: AtomicU32 = AtomicU32::new(0);

static REQUEST: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// Batches written by the APP core / taken by the PRO core in the current transfer.
static PRODUCED: AtomicU32 = AtomicU32::new(0);
static CONSUMED: AtomicU32 = AtomicU32::new(0);
/// Bumped by the PRO core to start a transfer (and to abandon one).
static EPOCH: AtomicU32 = AtomicU32::new(0);

struct Xfer(UnsafeCell<[u8; XFER_BYTES]>);
// SAFETY: the two cores take turns, ordered by PRODUCED / CONSUMED.
unsafe impl Sync for Xfer {}
static XFER: Xfer = Xfer(UnsafeCell::new([0; XFER_BYTES]));

/// Tell the screenshot path where the framebuffer is.
pub fn register(frame: *mut u8, w: usize, h: usize) {
    assert!(batch(w) > 0);
    FRAME_W.store(w as u32, Release);
    FRAME_H.store(h as u32, Release);
    FRAME.store(frame, Release);
}

/// The APP-core half: serve snapshot requests forever.
pub async fn serve() -> ! {
    loop {
        REQUEST.wait().await;
        let epoch = EPOCH.load(Acquire);
        let (frame, w, h) = (
            FRAME.load(Acquire),
            FRAME_W.load(Acquire) as usize,
            FRAME_H.load(Acquire) as usize,
        );
        if frame.is_null() {
            continue;
        }
        let rows_of = batch(w);
        let batches = h.div_ceil(rows_of);
        let t0 = Instant::now();
        'transfer: for k in 0..batches {
            // wait until the other core has taken the previous batch
            while CONSUMED.load(Acquire) != k as u32 {
                if EPOCH.load(Acquire) != epoch || t0.elapsed() > Duration::from_millis(600) {
                    break 'transfer;
                }
                core::hint::spin_loop();
            }
            let rows = rows_of.min(h - k * rows_of);
            // SAFETY: CONSUMED == k: the PRO core is not reading the buffer; the framebuffer
            // is only written by the UI task, which is not running while this task is.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    frame.add(k * rows_of * w * 2),
                    (*XFER.0.get()).as_mut_ptr(),
                    rows * w * 2,
                );
            }
            PRODUCED.store(k as u32 + 1, Release);
        }
    }
}

/// The PRO-core half.
pub struct CrossCoreScreen {
    w: usize,
    h: usize,
    snapshot: RefCell<Vec<u8>>,
    frozen: Cell<u32>,
}

impl CrossCoreScreen {
    pub fn new(w: usize, h: usize) -> Self {
        Self {
            w,
            h,
            snapshot: RefCell::new(Vec::new()),
            frozen: Cell::new(0),
        }
    }

    fn take(&self) -> bool {
        let mut snap = self.snapshot.borrow_mut();
        snap.clear();
        snap.resize(self.w * self.h * 2, 0);
        PRODUCED.store(0, Release);
        CONSUMED.store(0, Release);
        EPOCH.fetch_add(1, AcqRel);
        REQUEST.signal(());
        let t0 = Instant::now();
        let rows_of = batch(self.w);
        let batches = self.h.div_ceil(rows_of);
        for k in 0..batches {
            while PRODUCED.load(Acquire) != k as u32 + 1 {
                if t0.elapsed() > Duration::from_millis(500) {
                    EPOCH.fetch_add(1, AcqRel); // abandon
                    return false;
                }
                core::hint::spin_loop();
            }
            let rows = rows_of.min(self.h - k * rows_of);
            let at = k * rows_of * self.w * 2;
            // SAFETY: PRODUCED == k + 1: the APP core has finished writing this batch
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (*XFER.0.get()).as_ptr(),
                    snap[at..].as_mut_ptr(),
                    rows * self.w * 2,
                );
            }
            CONSUMED.store(k as u32 + 1, Release);
        }
        log::info!("screen: snapshot in {} us", t0.elapsed().as_micros());
        true
    }
}

impl Screen for CrossCoreScreen {
    fn freeze(&self) {
        if self.frozen.get() == 0 && !self.take() {
            log::warn!("screen: the UI core did not answer; the screenshot is black");
        }
        self.frozen.set(self.frozen.get() + 1);
    }

    fn thaw(&self) {
        let n = self.frozen.get().saturating_sub(1);
        self.frozen.set(n);
        if n == 0 {
            // give the memory back
            *self.snapshot.borrow_mut() = Vec::new();
        }
    }

    fn read(&self, x: u16, y: u16, out: &mut [u16]) {
        let snap = self.snapshot.borrow();
        let at = (y as usize * self.w + x as usize) * 2;
        match snap.get(at..at + out.len() * 2) {
            Some(src) => {
                for (o, p) in out.iter_mut().zip(src.chunks_exact(2)) {
                    *o = super::from_wire([p[0], p[1]]);
                }
            }
            None => out.fill(0),
        }
    }
}
