//! State shared between an app's runner, the supervisor and the facade: all single-threaded
//! (`Rc`, `Cell`, `RefCell`); no borrow is ever held across an await point.

use alloc::collections::VecDeque;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use core::future::poll_fn;
use core::task::{Poll, Waker};

use apprt::{Control, Event, Key, LogLevel};
use embassy_time::Instant;

use crate::canvas::Canvas;
use crate::platform::Rect;

/// A change counter that tasks can wait on. `notify` wakes everybody; a waiter states the
/// generation it has seen, so a notification between its check and its wait is never lost.
pub(crate) struct Watch {
    gen: Cell<u32>,
    wakers: RefCell<Vec<Waker>>,
}

impl Watch {
    pub(crate) const fn new() -> Self {
        Watch {
            gen: Cell::new(0),
            wakers: RefCell::new(Vec::new()),
        }
    }

    pub(crate) fn gen(&self) -> u32 {
        self.gen.get()
    }

    pub(crate) fn notify(&self) {
        self.gen.set(self.gen.get().wrapping_add(1));
        // Take the list first: a waker may run arbitrary code.
        let wakers = core::mem::take(&mut *self.wakers.borrow_mut());
        for w in wakers {
            w.wake();
        }
    }

    /// Completes once the generation differs from `seen`; returns the new one.
    pub(crate) async fn changed(&self, seen: u32) -> u32 {
        poll_fn(|cx| {
            let now = self.gen.get();
            if now != seen {
                return Poll::Ready(now);
            }
            let mut wakers = self.wakers.borrow_mut();
            if !wakers.iter().any(|w| w.will_wake(cx.waker())) {
                wakers.push(cx.waker().clone());
            }
            Poll::Pending
        })
        .await
    }
}

/// Which of the two app places an app occupies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// The foreground app: started by `run` from the shell or by the user.
    Foreground,
    /// The home app: draws the home screen instead of the built-in clock.
    Home,
}

impl Slot {
    pub(crate) fn tag(self) -> &'static str {
        match self {
            Slot::Foreground => "fg",
            Slot::Home => "home",
        }
    }
}

/// Why the service killed an app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KillReason {
    /// `stop`.
    Stopped,
    /// The shell command that ran it was cancelled.
    Cancelled,
    /// Another app was started in its place.
    Replaced,
    /// `home set` changed the home app.
    Changed,
    /// The home app was hidden for a long time.
    Unloaded,
    /// The memory was needed for the foreground app.
    Evicted,
}

impl KillReason {
    pub(crate) fn text(self) -> &'static str {
        match self {
            KillReason::Stopped => "stopped",
            KillReason::Cancelled => "stopped: the command that ran it was cancelled",
            KillReason::Replaced => "stopped: another app was started",
            KillReason::Changed => "stopped: the home app was changed",
            KillReason::Unloaded => "unloaded while hidden",
            KillReason::Evicted => "unloaded to make room for the foreground app",
        }
    }
}

/// The last bytes an app logged. A byte ring with a running total, so that a follower (`run`
/// in the shell) can read from its own position and learn how much it missed.
pub(crate) struct LogRing {
    buf: VecDeque<u8>,
    cap: usize,
    total: u64,
}

impl LogRing {
    pub(crate) fn new(cap: usize) -> Self {
        let cap = cap.max(256);
        let mut buf = VecDeque::new();
        let _ = buf.try_reserve_exact(cap);
        LogRing { buf, cap, total: 0 }
    }

    /// Appends one line made of `parts` (the newline is added).
    pub(crate) fn push_line(&mut self, parts: &[&str]) {
        for part in parts.iter().map(|p| p.as_bytes()).chain([&b"\n"[..]]) {
            for &b in part {
                if self.buf.len() >= self.cap {
                    self.buf.pop_front();
                }
                self.buf.push_back(b);
            }
            self.total += part.len() as u64;
        }
    }

    /// Bytes written since the start of the app.
    #[cfg(test)]
    pub(crate) fn total(&self) -> u64 {
        self.total
    }

    /// Copies bytes from position `from` into `out`. Returns `(skipped, copied)`: how many
    /// bytes between `from` and the oldest byte still held were lost, and how many were copied.
    pub(crate) fn read(&self, from: u64, out: &mut [u8]) -> (u64, usize) {
        let oldest = self.total - self.buf.len() as u64;
        let start = from.max(oldest);
        let skipped = start - from.min(start);
        let offset = (start - oldest) as usize;
        let mut n = 0;
        for (o, b) in out.iter_mut().zip(self.buf.iter().skip(offset)) {
            *o = *b;
            n += 1;
        }
        (skipped, n)
    }

    /// The last complete lines, at most `max_lines` and `max_bytes`.
    pub(crate) fn tail(&self, max_lines: usize, max_bytes: usize) -> String {
        let bytes: Vec<u8> = self.buf.iter().copied().collect();
        let text = String::from_utf8_lossy(&bytes);
        let mut lines: Vec<&str> = text.lines().collect();
        if self.total > self.buf.len() as u64 && !lines.is_empty() {
            // The oldest line is probably cut.
            lines.remove(0);
        }
        let mut out = String::new();
        let skip = lines.len().saturating_sub(max_lines);
        for l in &lines[skip..] {
            if out.len() + l.len() + 1 > max_bytes {
                break;
            }
            out.push_str(l);
            out.push('\n');
        }
        out
    }
}

/// Input as an app sees it.
pub(crate) struct InputState {
    pub(crate) queue: VecDeque<Event>,
    pub(crate) cap: usize,
    pub(crate) touch: Option<(i16, i16)>,
    pub(crate) keys: u8,
}

impl InputState {
    pub(crate) fn push(&mut self, ev: Event) {
        match ev {
            Event::TouchDown { x, y } | Event::TouchMove { x, y } => self.touch = Some((x, y)),
            Event::TouchUp { .. } => self.touch = None,
            Event::KeyDown(k) => self.keys |= 1 << k as u8,
            Event::KeyUp(k) => self.keys &= !(1 << k as u8),
        }
        if self.queue.len() >= self.cap {
            // Moves are the expendable ones: merge into the previous move or drop the oldest.
            if let (Event::TouchMove { .. }, Some(Event::TouchMove { .. })) =
                (ev, self.queue.back())
            {
                self.queue.pop_back();
            } else if let Some(i) = self
                .queue
                .iter()
                .position(|e| matches!(e, Event::TouchMove { .. }))
            {
                self.queue.remove(i);
            } else if matches!(ev, Event::TouchMove { .. }) {
                return;
            } else {
                self.queue.pop_front();
            }
        }
        self.queue.push_back(ev);
    }

    /// Ends whatever is held (the app lost the screen): the app sees the releases when it is
    /// back, so its state machine cannot get stuck in "pressed".
    pub(crate) fn release_all(&mut self) {
        if let Some((x, y)) = self.touch {
            self.push(Event::TouchUp { x, y });
        }
        for (bit, key) in [(1u8, Key::A), (2, Key::B), (4, Key::C)] {
            if self.keys & bit != 0 {
                self.push(Event::KeyUp(key));
            }
        }
    }
}

/// Memory an app holds, by class.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemUse {
    /// Engine, translated code, store and instance (estimate unless a heap probe is
    /// configured), without the linear memory.
    pub heap: usize,
    /// The app's linear memory.
    pub linear: usize,
    /// Backing store of the app's picture.
    pub screen: usize,
    /// The heap figure was measured with the configured probe.
    pub measured: bool,
}

impl MemUse {
    /// Share that a size-routing allocator (threshold 256 bytes) keeps in internal RAM:
    /// the small bookkeeping blocks, about 2 KB plus 1/16 of the engine heap (measured:
    /// 3.8 KB of 38 KB for a small app, 11 KB of 227 KB for a large one).
    pub fn internal(&self) -> usize {
        2048 + self.heap / 16
    }

    /// Everything else: translated code, linear memory, the picture.
    pub fn external(&self) -> usize {
        self.heap + self.linear + self.screen
    }
}

/// One loaded app.
pub(crate) struct AppShared {
    pub(crate) id: u32,
    pub(crate) slot: Slot,
    pub(crate) name: String,
    pub(crate) path: String,
    pub(crate) fullscreen: bool,
    pub(crate) size: (u16, u16),
    pub(crate) control: Control,
    pub(crate) canvas: RefCell<Canvas>,
    pub(crate) input: RefCell<InputState>,
    pub(crate) input_watch: Watch,
    pub(crate) log: RefCell<LogRing>,
    pub(crate) log_watch: Watch,
    /// The surface rectangle and generation the picture was last copied to in full.
    pub(crate) shown: Cell<Option<(Rect, u32)>>,
    /// The app currently has the surface (set by the supervisor).
    pub(crate) on_screen: Cell<bool>,
    /// The runner is paused (set by the supervisor: the home app while nobody sees it).
    pub(crate) paused: Cell<bool>,
    pub(crate) kill_reason: Cell<Option<KillReason>>,
    pub(crate) started: Instant,
    pub(crate) mem: Cell<MemUse>,
    pub(crate) frames: Cell<u64>,
    pub(crate) fuel: Cell<u64>,
    /// Time spent inside polls of the app's runner, in microseconds.
    pub(crate) busy_us: Cell<u64>,
    /// Start of the current rate window: time, fuel and busy time then.
    pub(crate) window: Cell<(Instant, u64, u64)>,
    /// Rates of the last complete window: fuel per second, busy microseconds per second.
    pub(crate) rate: Cell<(u64, u64)>,
    pub(crate) backlight_changed: Cell<bool>,
    /// The app has called `frame()` at least once: its picture is worth showing.
    pub(crate) presented: Cell<bool>,
    /// The run is over; the log is complete.
    pub(crate) ended: Cell<bool>,
    /// The app waited for time to pass (sleep, frame pacing, input, network, audio) since
    /// the governor last looked: its CPU burst starts again from zero.
    pub(crate) rested: Cell<bool>,
}

impl AppShared {
    pub(crate) fn log_line(&self, level: LogLevel, msg: &str) {
        let prefix = match level {
            LogLevel::Error => "error: ",
            LogLevel::Warn => "warning: ",
            LogLevel::Info => "",
            LogLevel::Debug => "debug: ",
        };
        self.log.borrow_mut().push_line(&[prefix, msg]);
        self.log_watch.notify();
    }

    /// A line from the service itself (limits hit, why the app ended).
    pub(crate) fn note(&self, msg: &str) {
        self.log.borrow_mut().push_line(&["[", msg, "]"]);
        self.log_watch.notify();
    }

    /// The app is gone: give back the picture (the log stays for whoever still reads it).
    pub(crate) fn retire(&self) {
        if let Some(tiny) = Canvas::new(1, 1) {
            *self.canvas.borrow_mut() = tiny;
        }
        self.input.borrow_mut().queue = VecDeque::new();
        self.ended.set(true);
        self.log_watch.notify();
    }

    pub(crate) fn kill(&self, why: KillReason) {
        if self.kill_reason.get().is_none() {
            self.kill_reason.set(Some(why));
        }
        self.control.kill();
    }

    /// Fuel per second and CPU share in permille over the recent past. `fuel_per_ms` converts
    /// fuel into time where the clock did not resolve the slices (virtual time, coarse ticks).
    pub(crate) fn rates(&self, now: Instant, fuel_per_ms: u32) -> (u64, u32) {
        let (start, fuel0, busy0) = self.window.get();
        let age_us = now.saturating_duration_since(start).as_micros();
        let (fuel_s, busy_s) = if age_us >= 1_000_000 {
            (
                (self.fuel.get() - fuel0).saturating_mul(1_000_000) / age_us,
                (self.busy_us.get() - busy0).saturating_mul(1_000_000) / age_us,
            )
        } else {
            self.rate.get()
        };
        let modelled = fuel_s.saturating_mul(1000) / fuel_per_ms.max(1) as u64;
        let busy = if busy_s == 0 { modelled } else { busy_s };
        (fuel_s, (busy / 1000).min(1000) as u32)
    }

    /// Rolls the rate window forward once it is a second old.
    pub(crate) fn roll_window(&self, now: Instant) {
        let (start, fuel0, busy0) = self.window.get();
        let age_us = now.saturating_duration_since(start).as_micros();
        if age_us >= 1_000_000 {
            self.rate.set((
                (self.fuel.get() - fuel0).saturating_mul(1_000_000) / age_us,
                (self.busy_us.get() - busy0).saturating_mul(1_000_000) / age_us,
            ));
            self.window.set((now, self.fuel.get(), self.busy_us.get()));
        }
    }
}

/// The handle of one `run`: what the starter waits on.
pub(crate) struct Ticket {
    /// The apps of this run in order (more than one when an app launches another). The
    /// follower of the log reads each to its end, so nothing is lost when an app comes and
    /// goes between two of its polls.
    pub(crate) apps: RefCell<Vec<Rc<AppShared>>>,
    /// Set when the run is over, or could not start.
    pub(crate) done: RefCell<Option<Result<Ended, String>>>,
    pub(crate) cancelled: Cell<bool>,
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ended {
    /// Shell exit status.
    pub(crate) code: i32,
    /// One line for humans when the end was not a plain `exit(0)`.
    pub(crate) message: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_ring_keeps_the_tail_and_counts_what_was_lost() {
        let mut ring = LogRing::new(256);
        for i in 0..100 {
            ring.push_line(&[&alloc::format!("line {i:03}")]);
        }
        assert_eq!(ring.total(), 900);
        let mut out = [0u8; 64];
        let (skipped, n) = ring.read(0, &mut out);
        assert_eq!(skipped, 900 - 256);
        assert_eq!(n, 64);
        let (skipped, n) = ring.read(891, &mut out);
        assert_eq!((skipped, &out[..n]), (0, &b"line 099\n"[..]));
        assert_eq!(ring.read(900, &mut out), (0, 0));
        let tail = ring.tail(3, 1000);
        assert_eq!(tail, "line 097\nline 098\nline 099\n");
        // The cut first line is not shown.
        assert!(ring.tail(1000, 10_000).starts_with("line 072\n"));
    }

    #[test]
    fn input_queue_drops_moves_first_and_releases_on_hide() {
        let mut input = InputState {
            queue: VecDeque::new(),
            cap: 4,
            touch: None,
            keys: 0,
        };
        input.push(Event::KeyDown(Key::B));
        input.push(Event::TouchDown { x: 1, y: 1 });
        for i in 0..10 {
            input.push(Event::TouchMove { x: i, y: i });
        }
        assert_eq!(input.queue.len(), 4);
        assert_eq!(input.queue[0], Event::KeyDown(Key::B));
        assert_eq!(input.queue[1], Event::TouchDown { x: 1, y: 1 });
        assert_eq!(input.queue[3], Event::TouchMove { x: 9, y: 9 });
        input.release_all();
        assert!(input.queue.contains(&Event::TouchUp { x: 9, y: 9 }));
        assert!(input.queue.contains(&Event::KeyUp(Key::B)));
        assert_eq!((input.touch, input.keys), (None, 0));
    }
}
