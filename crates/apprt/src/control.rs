//! Out-of-band control of a running app (kill, pause) from any task or core.

use core::sync::atomic::{AtomicU8, Ordering};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;

const KILL: u8 = 1;
const PAUSE: u8 = 2;

/// Shared between the task that runs an app and whoever supervises it. `Sync`: requests may come
/// from another executor or core.
///
/// A kill is honoured at the next slice boundary (at most `Limits::slice_fuel` instructions away)
/// and immediately when the app is parked in a blocking host call, whose future is dropped.
pub struct Control {
    flags: AtomicU8,
    wake: Signal<CriticalSectionRawMutex, ()>,
}

impl Control {
    pub const fn new() -> Self {
        Control {
            flags: AtomicU8::new(0),
            wake: Signal::new(),
        }
    }

    /// Ask the runner to stop the app. Sticky until [`Control::reset`].
    pub fn kill(&self) {
        self.flags.fetch_or(KILL, Ordering::SeqCst);
        self.wake.signal(());
    }

    /// Stop giving the app CPU time. A blocking host call already in flight completes first.
    pub fn pause(&self) {
        self.flags.fetch_or(PAUSE, Ordering::SeqCst);
        self.wake.signal(());
    }

    /// Undo [`Control::pause`].
    pub fn resume(&self) {
        self.flags.fetch_and(!PAUSE, Ordering::SeqCst);
        self.wake.signal(());
    }

    /// Clear all requests (before reusing the control for the next app).
    pub fn reset(&self) {
        self.flags.store(0, Ordering::SeqCst);
        self.wake.reset();
    }

    pub fn kill_requested(&self) -> bool {
        self.flags.load(Ordering::SeqCst) & KILL != 0
    }

    pub fn is_paused(&self) -> bool {
        self.flags.load(Ordering::SeqCst) & PAUSE != 0
    }

    /// Completes at the next kill/pause/resume request.
    pub(crate) async fn changed(&self) {
        self.wake.wait().await
    }

    /// Completes once a kill was requested.
    pub(crate) async fn killed(&self) {
        while !self.kill_requested() {
            self.changed().await;
        }
    }
}

impl Default for Control {
    fn default() -> Self {
        Self::new()
    }
}
