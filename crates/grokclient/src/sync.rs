//! A condition-variable style notifier for single-threaded cooperative tasks: any number of
//! waiters, woken together whenever shared state changed.

use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};

use embassy_time::{with_timeout, Duration};

/// One waiter's place in the event's table.
enum Slot {
    Free,
    /// Owned by a [`Wait`]; the waker is taken when the event fires.
    Taken(Option<Waker>),
}

/// "Something changed, look again."
///
/// Memory is bounded by the number of futures waiting at the same time: each waiter owns one
/// slot for as long as it lives and re-registers into the same slot on every poll (relying on
/// `Waker::will_wake` to avoid duplicates would not be sound: it may answer "no" for the same
/// task).
#[derive(Default)]
pub struct Event {
    generation: Cell<u32>,
    slots: RefCell<Vec<Slot>>,
}

/// The future returned by [`Event::wait`].
pub struct Wait<'e> {
    event: &'e Event,
    seen: u32,
    slot: Option<usize>,
}

impl Future for Wait<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        if this.event.generation.get() != this.seen {
            return Poll::Ready(());
        }
        let mut slots = this.event.slots.borrow_mut();
        let index = match this.slot {
            Some(i) => i,
            None => {
                let i = match slots.iter().position(|s| matches!(s, Slot::Free)) {
                    Some(i) => i,
                    None => {
                        slots.push(Slot::Free);
                        slots.len() - 1
                    }
                };
                this.slot = Some(i);
                i
            }
        };
        match &mut slots[index] {
            Slot::Taken(Some(waker)) => waker.clone_from(cx.waker()),
            slot => *slot = Slot::Taken(Some(cx.waker().clone())),
        }
        Poll::Pending
    }
}

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        if let Some(i) = self.slot {
            if let Some(slot) = self.event.slots.borrow_mut().get_mut(i) {
                *slot = Slot::Free;
            }
        }
    }
}

impl Event {
    pub const fn new() -> Self {
        Self {
            generation: Cell::new(0),
            slots: RefCell::new(Vec::new()),
        }
    }

    /// Wakes every current waiter.
    pub fn notify(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        // Collect first: a waker may run code that touches the table.
        let mut wakers: Vec<Waker> = Vec::new();
        for slot in self.slots.borrow_mut().iter_mut() {
            if let Slot::Taken(waker) = slot {
                wakers.extend(waker.take());
            }
        }
        for w in wakers {
            w.wake();
        }
    }

    /// Completes at the next [`Event::notify`] after this call (not after the first poll, so a
    /// check-then-wait sequence without an await in between cannot miss a notification).
    pub fn wait(&self) -> Wait<'_> {
        Wait {
            event: self,
            seen: self.generation.get(),
            slot: None,
        }
    }

    /// Number of slots in the waiter table: it never exceeds the largest number of
    /// simultaneous waiters.
    #[cfg(test)]
    pub fn table_len(&self) -> usize {
        self.slots.borrow().len()
    }

    /// Waits until `check` returns a value, re-evaluating it after every notification.
    pub async fn until<V>(&self, mut check: impl FnMut() -> Option<V>) -> V {
        loop {
            if let Some(v) = check() {
                return v;
            }
            self.wait().await;
        }
    }

    /// As [`Event::until`], giving up after `timeout`.
    pub async fn until_timeout<V>(
        &self,
        timeout: Duration,
        check: impl FnMut() -> Option<V>,
    ) -> Option<V> {
        with_timeout(timeout, self.until(check)).await.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::block_on;
    use embassy_time::Timer;

    #[test]
    fn wakes_all_waiters_and_times_out() {
        block_on(async {
            let event = Event::new();
            let flag = Cell::new(0);
            let flag = &flag;
            let waiter = |want: i32| event.until(move || (flag.get() >= want).then_some(want));
            let setter = async {
                Timer::after(Duration::from_millis(5)).await;
                flag.set(1);
                event.notify();
                Timer::after(Duration::from_millis(5)).await;
                flag.set(2);
                event.notify();
            };
            let (a, b, ()) = embassy_futures::join::join3(waiter(1), waiter(2), setter).await;
            assert_eq!((a, b), (1, 2));
            assert_eq!(
                event
                    .until_timeout(Duration::from_millis(10), || None::<()>)
                    .await,
                None
            );
            assert_eq!(
                event
                    .until_timeout(Duration::from_millis(10), || Some(7))
                    .await,
                Some(7)
            );
            // Polling a waiter over and over (timers firing in the same task) does not grow
            // the table, and finished waiters give their slot back.
            for _ in 0..200 {
                let tick = Timer::after(Duration::from_micros(50));
                embassy_futures::select::select3(event.wait(), event.wait(), tick).await;
            }
            assert!(event.table_len() <= 2, "{}", event.table_len());
        });
    }
}
