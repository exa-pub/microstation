//! An app's picture on its way to the framebuffer, across the cores.
//!
//! The app service draws on the network core; the framebuffer belongs to the UI task on the
//! other core. The picture crosses in strips through one transfer buffer (on the heap: PSRAM on
//! the device, which both cores may read and write as long as only one of them owns the buffer
//! at a time):
//!
//! ```text
//!  app service (network core)                         UI task (UI core)
//!  StripPort::blit(rect, generation, pixels) ─► [slot] ─► checks the generation against
//!     waits for "taken" before the next one             `ui.app_surface()`, writes the rows
//!  StripPort::present(rect, generation)      ─► [slot] ─► flushes the rectangle to the glass
//! ```
//!
//! The slot has one owner at a time: the sender between "taken" and "posted", the UI task
//! between "posted" and "taken". The two signals are the only synchronisation; nobody copies
//! under a critical section.

use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex as Cs;
use embassy_sync::signal::Signal;
use uimodel::Rect;

/// Pixels per strip: 32 rows of a 320-pixel screen (20 kB).
pub const STRIP_PX: usize = 10_240;

/// What a post is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripKind {
    /// Rows of pixels for `rect` (row-major, `rect.w * rect.h` of them).
    Pixels,
    /// Everything drawn since the last one inside `rect` should reach the glass.
    Present,
}

/// The header of a post.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StripHead {
    /// Pixels or present.
    pub kind: StripKind,
    /// Screen coordinates.
    pub rect: Rect,
    /// The surface generation the sender drew for: stale posts are dropped by the UI task.
    pub generation: u32,
}

/// The one-strip mailbox (part of [`crate::Shared`]).
pub struct StripSlot {
    /// The transfer buffer ([`STRIP_PX`] pixels), allocated by the sender; null before.
    data: AtomicPtr<u16>,
    /// True while the UI task owns `data`.
    posted_flag: AtomicBool,
    posted: Signal<Cs, StripHead>,
    taken: Signal<Cs, ()>,
}

// SAFETY: `data` is only touched by the side that owns the slot (see the module text):
// `StripPort` writes while `posted_flag` is false and never after posting until `taken` has
// been signalled; `StripSlot::take` reads only between `posted` and `taken`.
unsafe impl Sync for StripSlot {}

impl Default for StripSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl StripSlot {
    /// An empty slot.
    pub const fn new() -> Self {
        Self {
            data: AtomicPtr::new(core::ptr::null_mut()),
            posted_flag: AtomicBool::new(false),
            posted: Signal::new(),
            taken: Signal::new(),
        }
    }

    /// UI task: the next post.
    pub async fn next(&self) -> StripHead {
        self.posted.wait().await
    }

    /// UI task: look at the pixels of the post just received with [`StripSlot::next`], then
    /// hand the slot back. `f` gets an empty slice for a [`StripKind::Present`].
    pub fn take<R>(&self, head: &StripHead, f: impl FnOnce(&[u16]) -> R) -> R {
        let n = match head.kind {
            StripKind::Pixels => ((head.rect.w.max(0) * head.rect.h.max(0)) as usize).min(STRIP_PX),
            StripKind::Present => 0,
        };
        let data = self.data.load(Ordering::Acquire);
        let px: &[u16] = if data.is_null() {
            &[]
        } else {
            // SAFETY: the buffer is `STRIP_PX` long and never freed; between `posted` and
            // `taken` it is this side's
            unsafe { core::slice::from_raw_parts(data, n) }
        };
        let r = f(px);
        self.posted_flag.store(false, Ordering::Release);
        self.taken.signal(());
        r
    }
}

/// The sending side (one per station, on the network core).
pub struct StripPort<'a> {
    slot: &'a StripSlot,
}

impl<'a> StripPort<'a> {
    /// The sender of `slot`. Only one may exist; it gives the slot its transfer buffer (for
    /// the life of the program).
    pub fn new(slot: &'a StripSlot) -> Self {
        if slot.data.load(Ordering::Acquire).is_null() {
            let buf = alloc::vec![0u16; STRIP_PX].into_boxed_slice();
            slot.data
                .store(alloc::boxed::Box::leak(buf).as_mut_ptr(), Ordering::Release);
        }
        Self { slot }
    }

    /// Wait until the UI task has given the slot back (also after a cancelled post).
    async fn free(&self) {
        while self.slot.posted_flag.load(Ordering::Acquire) {
            self.slot.taken.wait().await;
        }
        self.slot.taken.reset();
    }

    /// Send rows: `fill` writes `rect.w * rect.h` pixels (at most [`STRIP_PX`]). Returns when
    /// the slot is on its way; the next call waits until the UI task has taken it.
    pub async fn blit(&self, rect: Rect, generation: u32, fill: impl FnOnce(&mut [u16])) {
        let n = (rect.w.max(0) * rect.h.max(0)) as usize;
        debug_assert!(n <= STRIP_PX);
        self.free().await;
        let data = self.slot.data.load(Ordering::Acquire);
        // SAFETY: the buffer is `STRIP_PX` long (set in `new`); the slot is free, so it is
        // this side's until it is posted
        fill(unsafe { core::slice::from_raw_parts_mut(data, n.min(STRIP_PX)) });
        self.post(StripHead {
            kind: StripKind::Pixels,
            rect,
            generation,
        });
    }

    /// Ask for `rect` to be brought to the glass and wait until that is done (on a slow panel:
    /// until the panel can take the next update).
    pub async fn present(&self, rect: Rect, generation: u32) {
        self.free().await;
        self.post(StripHead {
            kind: StripKind::Present,
            rect,
            generation,
        });
        self.free().await;
    }

    fn post(&self, head: StripHead) {
        self.slot.posted_flag.store(true, Ordering::Release);
        self.slot.posted.signal(head);
    }
}
