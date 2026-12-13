//! A second task for one future of the station.
//!
//! The network core's side of the station is one task, and a task is polled as a whole:
//! whatever wakes it — a microphone block, a segment in a call's socket — goes through
//! every future that is waiting anywhere in it. During a call that happens some hundred
//! times a second, and a profile of that core while a call read the rest of a cut-off
//! answer showed a sixth of its time in futures that had nothing to do with the call.
//!
//! [`Side::run`] lets a future be polled by another task of the same executor instead: the
//! firmware spawns one that runs [`Side::serve`]. The future stays where it is — in its
//! caller's frame, with everything it borrows — and only the polling moves: a wake meant
//! for it wakes the serving task, which polls it and nothing else; the caller sleeps until
//! it has finished (or drops it, as it would have dropped it before). Without a serving task
//! (the simulator, the tests, a board that does not spawn one) `run` is a plain `await`.
//!
//! One future at a time; caller and serving task must belong to the same executor (they
//! take turns on one thread, which is what makes handing the pointer over sound).
use core::cell::Cell;
use core::future::{poll_fn, Future};
use core::pin::{pin, Pin};
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use core::task::Poll;

use embassy_sync::blocking_mutex::{raw::CriticalSectionRawMutex as Cs, Mutex};
use embassy_sync::signal::Signal;
use embassy_sync::waitqueue::AtomicWaker;

type Erased = *mut (dyn Future<Output = ()> + 'static);

pub struct Side {
    served: AtomicBool,
    /// The future to poll, while `run` holds it.
    slot: Mutex<Cs, Cell<Option<Erased>>>,
    /// A future was put into the slot.
    start: Signal<Cs, ()>,
    /// The serving task, to be told that the slot was emptied under it.
    server: AtomicWaker,
    /// The future has finished.
    done: Signal<Cs, ()>,
}

// SAFETY: the pointer in the slot is only dereferenced by the serving task, on the executor
// that also runs the future's owner (see `run`); everything else is `Sync` by itself.
unsafe impl Sync for Side {}

impl Default for Side {
    fn default() -> Self {
        Self::new()
    }
}

impl Side {
    pub const fn new() -> Self {
        Self {
            served: AtomicBool::new(false),
            slot: Mutex::new(Cell::new(None)),
            start: Signal::new(),
            server: AtomicWaker::new(),
            done: Signal::new(),
        }
    }

    /// Runs `fut` to its end in the serving task, if there is one, and returns its output.
    /// Dropping this stops the polling; `fut` stays its owner's.
    ///
    /// (By reference on purpose: the futures this is for are tens of kilobytes, and one
    /// handed over by value crosses the stack on its way — seen on the board as 17 kB more
    /// of the main stack at start.)
    pub async fn run<F: Future>(&self, mut fut: Pin<&mut F>) -> F::Output {
        if !self.served.load(Relaxed) || self.slot.lock(|s| s.get()).is_some() {
            return fut.await;
        }
        let mut out = None;
        {
            let out = &mut out;
            let mut held = pin!(async move { *out = Some(fut.as_mut().await) });
            let ptr: *mut (dyn Future<Output = ()> + '_) =
                unsafe { held.as_mut().get_unchecked_mut() };
            // SAFETY (the lifetime): the pointer leaves the slot before `held` is dropped —
            // when the future has finished (the serving task takes it out) or by the guard
            // below — and the serving task cannot be inside a poll of it at that moment:
            // it runs on the same executor thread as this function.
            let ptr: Erased = unsafe { core::mem::transmute(ptr) };
            struct Guard<'a>(&'a Side);
            impl Drop for Guard<'_> {
                fn drop(&mut self) {
                    self.0.slot.lock(|s| s.set(None));
                    self.0.server.wake();
                }
            }
            let _guard = Guard(self);
            self.done.reset();
            self.slot.lock(|s| s.set(Some(ptr)));
            self.start.signal(());
            self.done.wait().await;
        }
        // (`done` is only signalled once the output is there)
        match out {
            Some(out) => out,
            None => unreachable!(),
        }
    }

    /// The serving task: polls what `run` hands over. Never returns.
    pub async fn serve(&self) -> ! {
        self.served.store(true, Relaxed);
        loop {
            self.start.wait().await;
            poll_fn(|cx| {
                self.server.register(cx.waker());
                let Some(ptr) = self.slot.lock(|s| s.get()) else {
                    // (its owner has dropped it)
                    return Poll::Ready(());
                };
                // SAFETY: see `run`: the future is pinned and alive while it is in the slot
                let fut = unsafe { Pin::new_unchecked(&mut *ptr) };
                match fut.poll(cx) {
                    Poll::Ready(()) => {
                        self.slot.lock(|s| s.set(None));
                        self.done.signal(());
                        Poll::Ready(())
                    }
                    Poll::Pending => Poll::Pending,
                }
            })
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use embassy_futures::select::{select, Either};
    use embassy_futures::yield_now;

    #[test]
    fn a_future_is_run_by_the_serving_task_and_may_be_dropped_half_way() {
        let side = Side::new();
        // without a serving task: a plain await
        assert_eq!(embassy_futures::block_on(side.run(pin!(async { 5 }))), 5);
        let polled_by_server = Cell::new(0);
        let user = async {
            // (let the serving task start)
            yield_now().await;
            let borrowed = [1, 2, 3];
            let sum = side
                .run(pin!(async {
                    for _ in 0..3 {
                        yield_now().await;
                    }
                    borrowed.iter().sum::<i32>()
                }))
                .await;
            assert_eq!(sum, 6);
            // dropped while it waits: the slot is free again, and the next one runs
            let mut pending = pin!(core::future::pending::<()>());
            let never = side.run(pending.as_mut());
            assert!(matches!(
                select(never, async {
                    for _ in 0..4 {
                        yield_now().await;
                    }
                })
                .await,
                Either::Second(())
            ));
            assert_eq!(side.run(pin!(async { 8 })).await, 8);
        };
        let server = async {
            poll_fn(|_| {
                polled_by_server.set(polled_by_server.get() + 1);
                Poll::Ready(())
            })
            .await;
            side.serve().await
        };
        match embassy_futures::block_on(select(server, user)) {
            Either::Second(()) => {}
            Either::First(never) => never,
        }
        assert!(side.served.load(Relaxed) && polled_by_server.get() == 1);
    }
}
