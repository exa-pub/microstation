//! The replay's clock (the `embassy-time` driver of this program): virtual microseconds that the
//! replay sets from the capture's records. Nothing waits on it: a future that would wait is
//! polled once and dropped (the session's waits are cancel-safe).

use std::cell::Cell;
use std::future::Future;
use std::pin::{pin, Pin};
use std::task::{Context, Poll, Waker};

/// The clock starts here, not at 0: code that subtracts a span from "now" stays positive.
const START_US: u64 = 1_000_000;

thread_local! {
    static NOW: Cell<u64> = const { Cell::new(START_US) };
}

struct Virtual;

impl embassy_time_driver::Driver for Virtual {
    fn now(&self) -> u64 {
        NOW.with(Cell::get)
    }

    fn schedule_wake(&self, _at: u64, _waker: &Waker) {}
}

embassy_time_driver::time_driver_impl!(static DRIVER: Virtual = Virtual);

/// A new replay: the clock goes back to its start.
pub fn reset() {
    NOW.with(|n| n.set(START_US));
}

/// The capture's time `t_us` (it never goes back).
pub fn set(t_us: u64) {
    NOW.with(|n| n.set(n.get().max(START_US + t_us)));
}

/// Microseconds since the capture began.
pub fn now_us() -> u64 {
    NOW.with(Cell::get) - START_US
}

pub fn poll_once<F: Future>(f: Pin<&mut F>) -> Poll<F::Output> {
    f.poll(&mut Context::from_waker(Waker::noop()))
}

/// A future that has everything it needs (writes to the in-memory line): its result.
pub fn ready<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    for _ in 0..64 {
        if let Poll::Ready(out) = poll_once(f.as_mut()) {
            return out;
        }
    }
    panic!("a step the replay runs at once did not finish")
}
