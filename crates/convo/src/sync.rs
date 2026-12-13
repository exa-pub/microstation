//! A condition-style notifier for the actors of one executor.

use core::cell::{Cell, RefCell};
use core::future::poll_fn;
use core::task::Poll;

use embassy_sync::waitqueue::MultiWakerRegistration;

/// "Something changed, look again." Any number of waiters; nothing is lost between a check
/// and the wait because waiting is tied to a generation counter.
pub(crate) struct Notify {
    generation: Cell<u32>,
    wakers: RefCell<MultiWakerRegistration<4>>,
}

impl Notify {
    pub(crate) const fn new() -> Self {
        Self {
            generation: Cell::new(0),
            wakers: RefCell::new(MultiWakerRegistration::new()),
        }
    }

    pub(crate) fn notify(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.wakers.borrow_mut().wake();
    }

    pub(crate) fn generation(&self) -> u32 {
        self.generation.get()
    }

    /// Completes once the generation differs from `seen`.
    pub(crate) async fn changed_since(&self, seen: u32) {
        poll_fn(|cx| {
            if self.generation.get() != seen {
                Poll::Ready(())
            } else {
                self.wakers.borrow_mut().register(cx.waker());
                Poll::Pending
            }
        })
        .await
    }

    /// Completes at the next notification after its first poll.
    pub(crate) async fn wait(&self) {
        let seen = self.generation.get();
        self.changed_since(seen).await
    }

    /// Waits until `check` returns a value, looking again after every notification.
    pub(crate) async fn until<V>(&self, mut check: impl FnMut() -> Option<V>) -> V {
        loop {
            let seen = self.generation.get();
            if let Some(v) = check() {
                return v;
            }
            self.changed_since(seen).await;
        }
    }
}
