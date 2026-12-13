//! Virtual time: an `embassy-time` driver whose clock is per thread and only moves when every
//! task waits, and the single-thread runner that goes with it. A ten-minute scenario runs in
//! milliseconds and is deterministic; tests run in parallel, each on its own clock.

use std::cell::RefCell;
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::vec::Vec;

use embassy_time_driver::{Driver, TICK_HZ};

struct State {
    /// Now, in driver ticks.
    now: u64,
    timers: Vec<(u64, Waker)>,
}

std::thread_local! {
    static STATE: RefCell<State> = const { RefCell::new(State { now: 0, timers: Vec::new() }) };
}

struct VirtualDriver;

impl Driver for VirtualDriver {
    fn now(&self) -> u64 {
        STATE.with(|s| s.borrow().now)
    }

    fn schedule_wake(&self, at: u64, waker: &Waker) {
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            if let Some(t) = s.timers.iter_mut().find(|t| t.1.will_wake(waker)) {
                t.0 = t.0.min(at);
            } else {
                s.timers.push((at, waker.clone()));
            }
        })
    }
}

embassy_time_driver::time_driver_impl!(static DRIVER: VirtualDriver = VirtualDriver);

struct Flag(AtomicBool);

impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

/// Wakes every timer that is due; returns the next deadline.
fn fire_due() -> Option<u64> {
    let due: Vec<Waker> = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let now = s.now;
        let mut due = Vec::new();
        s.timers.retain(|(at, w)| {
            if *at <= now {
                due.push(w.clone());
                false
            } else {
                true
            }
        });
        due
    });
    for w in due {
        w.wake();
    }
    STATE.with(|s| s.borrow().timers.iter().map(|t| t.0).min())
}

/// Runs a future to completion on this thread in virtual time. The clock continues from
/// where an earlier `run` on the same thread left it.
///
/// # Panics
/// If the future waits for something that no timer will ever bring (a deadlock in the test).
pub fn run<F: Future>(fut: F) -> F::Output {
    STATE.with(|s| s.borrow_mut().timers.clear());
    let flag = Arc::new(Flag(AtomicBool::new(true)));
    let waker = Waker::from(flag.clone());
    let mut cx = Context::from_waker(&waker);
    let mut fut = pin!(fut);
    loop {
        let next = fire_due();
        if flag.0.swap(false, Ordering::AcqRel) {
            if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
                return out;
            }
            continue;
        }
        match next {
            Some(at) => STATE.with(|s| {
                let mut s = s.borrow_mut();
                s.now = s.now.max(at);
            }),
            None => panic!("virtual time: every task waits and no timer is pending"),
        }
    }
}

/// Virtual milliseconds since the first `run` on this thread.
pub fn now_ms() -> u64 {
    STATE.with(|s| s.borrow().now) * 1000 / TICK_HZ
}
