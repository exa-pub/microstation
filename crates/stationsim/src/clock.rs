//! The `embassy-time` driver of the simulation and the single-thread runner that goes with it.
//!
//! Time is per thread (tests run in parallel, each with its own clock) and comes in two
//! flavours: **virtual** — when every task is waiting, the clock jumps to the next timer, so a
//! ten-minute scenario runs in milliseconds and is deterministic — and **real**, where the
//! runner sleeps until the next timer or until another thread wakes a task (used by the host
//! simulator when it talks to real sockets or a person).

use std::cell::RefCell;
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::Thread;

use embassy_time_driver::Driver;

/// How simulated time advances.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeMode {
    /// Jump to the next timer whenever nothing is runnable.
    Virtual,
    /// Follow the host's clock.
    Real,
}

struct State {
    mode: TimeMode,
    /// Virtual time in microseconds (the driver ticks at 1 MHz).
    now: u64,
    /// Real mode: where `now` was at `anchor`.
    anchor: std::time::Instant,
    base: u64,
    timers: Vec<(u64, Waker)>,
    /// Blocking operations running on helper threads for this simulation (see [`offload`]).
    external: Arc<AtomicUsize>,
}

impl State {
    fn now(&self) -> u64 {
        match self.mode {
            TimeMode::Virtual => self.now,
            TimeMode::Real => self.base + self.anchor.elapsed().as_micros() as u64,
        }
    }
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State {
        mode: TimeMode::Virtual,
        now: 0,
        anchor: std::time::Instant::now(),
        base: 0,
        timers: Vec::new(),
        external: Arc::new(AtomicUsize::new(0)),
    });
}

struct SimDriver;

impl Driver for SimDriver {
    fn now(&self) -> u64 {
        STATE.with(|s| s.borrow().now())
    }

    fn schedule_wake(&self, at: u64, waker: &Waker) {
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            // one entry per task is enough: keep the earliest deadline of a waker
            if let Some(t) = s.timers.iter_mut().find(|t| t.1.will_wake(waker)) {
                t.0 = t.0.min(at);
            } else {
                s.timers.push((at, waker.clone()));
            }
        })
    }
}

embassy_time_driver::time_driver_impl!(static DRIVER: SimDriver = SimDriver);

struct Notify {
    woken: AtomicBool,
    thread: Thread,
}

impl Wake for Notify {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        self.thread.unpark();
    }
}

/// Wake every timer that is due; returns the next deadline.
fn fire_due() -> Option<u64> {
    let due: Vec<Waker> = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let now = s.now();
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

/// Run a future to completion on this thread with simulated time. In virtual mode the clock
/// continues from where an earlier `run` on the same thread left it (a "reboot" keeps time).
///
/// # Panics
/// In virtual mode, if the future waits for something that no timer will ever bring.
pub fn run<F: Future>(mode: TimeMode, fut: F) -> F::Output {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let now = s.now();
        s.mode = mode;
        s.now = now;
        s.base = now;
        s.anchor = std::time::Instant::now();
        s.timers.clear();
    });
    let notify = Arc::new(Notify {
        woken: AtomicBool::new(true),
        thread: std::thread::current(),
    });
    let waker = Waker::from(notify.clone());
    let mut cx = Context::from_waker(&waker);
    let mut fut = pin!(fut);
    loop {
        let next = fire_due();
        if notify.woken.swap(false, Ordering::AcqRel) {
            if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
                return out;
            }
            continue;
        }
        let external = STATE.with(|s| s.borrow().external.load(Ordering::Acquire));
        match (mode, next) {
            // something outside the simulation is in flight (a socket, a file): virtual time
            // stands still until it reports back
            (TimeMode::Virtual, _) if external > 0 => {
                std::thread::park_timeout(std::time::Duration::from_millis(1))
            }
            (TimeMode::Virtual, Some(at)) => STATE.with(|s| {
                let mut s = s.borrow_mut();
                s.now = s.now.max(at);
            }),
            (TimeMode::Virtual, None) => {
                panic!("simulation deadlock: every task waits and no timer is pending")
            }
            (TimeMode::Real, Some(at)) => {
                let now = STATE.with(|s| s.borrow().now());
                if at > now {
                    std::thread::park_timeout(std::time::Duration::from_micros(at - now));
                }
            }
            (TimeMode::Real, None) => std::thread::park(),
        }
    }
}

/// Simulated time in microseconds since the first `run` on this thread.
pub fn now_micros() -> u64 {
    STATE.with(|s| s.borrow().now())
}

/// Run a blocking operation (socket I/O, a subprocess) on a helper thread and wait for it
/// without blocking the simulation. While it runs, virtual time does not advance.
pub async fn offload<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    struct Slot<T> {
        value: Option<T>,
        waker: Option<Waker>,
    }
    let external = STATE.with(|s| s.borrow().external.clone());
    external.fetch_add(1, Ordering::AcqRel);
    let slot = Arc::new(Mutex::new(Slot {
        value: None,
        waker: None,
    }));
    let theirs = slot.clone();
    std::thread::spawn(move || {
        let v = f();
        let waker = {
            let mut s = theirs.lock().unwrap();
            s.value = Some(v);
            s.waker.take()
        };
        external.fetch_sub(1, Ordering::AcqRel);
        if let Some(w) = waker {
            w.wake();
        }
    });
    std::future::poll_fn(move |cx| {
        let mut s = slot.lock().unwrap();
        match s.value.take() {
            Some(v) => Poll::Ready(v),
            None => {
                s.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    })
    .await
}
