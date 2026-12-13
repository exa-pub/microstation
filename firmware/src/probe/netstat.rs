//! What one connection and the two cores do, once a second (`NET` lines in the log).
//!
//! Answers one question on a board: when a long transfer is slow — the rest of a cut-off
//! answer in a call, a download — does the reader wait for bytes, or do the bytes wait for
//! the reader? Counted for the connection that is watched (a call's line to `api.x.ai`, or
//! the next connection after [`WATCH_NEXT`] was set; `ncall` watches its download):
//!
//! * the bytes the TLS layer took from the socket, in how many reads, and for how long such a
//!   read had to wait because the socket was empty;
//! * how much was waiting when the reader came for more (the segments our TCP has parked):
//!   the most found, how often nothing, how often less than one segment of the window was
//!   left ("closed");
//! * the same for the writes: bytes, and the time a write waited for room;
//! * the radio's queue of received frames (its peak in that second, frames dropped);
//! * the time each core spent in the scheduler's idle loop (esp-rtos tells a tracer when a
//!   core goes idle and when it runs a thread again; cycles counted with the core's own
//!   counter).
//!
//! A line is printed for every second in which the watched connection moved 20 kB or more.
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

use embassy_time::Instant;
use netrun::tcp::{Error, Socket};

/// The next connection that is opened is watched (whatever its host).
pub static WATCH_NEXT: AtomicBool = AtomicBool::new(false);

pub static RD_BYTES: AtomicU32 = AtomicU32::new(0);
pub static RD_CALLS: AtomicU32 = AtomicU32::new(0);
pub static RD_WAIT_US: AtomicU32 = AtomicU32::new(0);
pub static RD_WAITS: AtomicU32 = AtomicU32::new(0);
pub static RD_COPY_US: AtomicU32 = AtomicU32::new(0);
pub static LEVEL_MAX: AtomicU32 = AtomicU32::new(0);
pub static LEVEL_EMPTY: AtomicU32 = AtomicU32::new(0);
pub static LEVEL_CLOSED: AtomicU32 = AtomicU32::new(0);
pub static CAPACITY: AtomicU32 = AtomicU32::new(0);
pub static WR_BYTES: AtomicU32 = AtomicU32::new(0);
pub static WR_CALLS: AtomicU32 = AtomicU32::new(0);
pub static WR_WAIT_US: AtomicU32 = AtomicU32::new(0);

/// Per core: in the idle loop since this cycle count, whether it is, cycles idle so far.
static IDLE_AT: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
static IDLE_ON: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];
pub static IDLE_CYCLES: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];

/// Should the connection to `host` be watched?
pub fn watch(host: &str) -> bool {
    WATCH_NEXT.swap(false, Relaxed) || host == "api.x.ai"
}

/// Adds the time a read or a write was waiting to a counter, also when it is dropped while
/// it waits.
struct Waiting(Option<Instant>, &'static AtomicU32);

impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some(since) = self.0 {
            self.1
                .fetch_add(since.elapsed().as_micros() as u32, Relaxed);
        }
    }
}

pub async fn read(sock: &mut Socket, buf: &mut [u8]) -> Result<usize, Error> {
    let (level, capacity) = (sock.recv_queue(), sock.recv_capacity());
    CAPACITY.store(capacity as u32, Relaxed);
    LEVEL_MAX.fetch_max(level as u32, Relaxed);
    if level == 0 {
        LEVEL_EMPTY.fetch_add(1, Relaxed);
    }
    if capacity - level < 1460 {
        LEVEL_CLOSED.fetch_add(1, Relaxed);
    }
    RD_CALLS.fetch_add(1, Relaxed);
    let mut waiting = Waiting(None, &RD_WAIT_US);
    let mut read = core::pin::pin!(sock.read(buf));
    let done = core::future::poll_fn(|cx| {
        let began = Instant::now();
        let polled = read.as_mut().poll(cx);
        if polled.is_pending() {
            if waiting.0.is_none() {
                waiting.0 = Some(Instant::now());
                RD_WAITS.fetch_add(1, Relaxed);
            }
        } else {
            RD_COPY_US.fetch_add(began.elapsed().as_micros() as u32, Relaxed);
        }
        polled
    })
    .await;
    if let Ok(n) = &done {
        RD_BYTES.fetch_add(*n as u32, Relaxed);
    }
    done
}

pub async fn write(sock: &mut Socket, buf: &[u8]) -> Result<usize, Error> {
    WR_CALLS.fetch_add(1, Relaxed);
    let mut waiting = Waiting(None, &WR_WAIT_US);
    let mut write = core::pin::pin!(sock.write(buf));
    let done = core::future::poll_fn(|cx| {
        let polled = write.as_mut().poll(cx);
        if polled.is_pending() && waiting.0.is_none() {
            waiting.0 = Some(Instant::now());
        }
        polled
    })
    .await;
    if let Ok(n) = &done {
        WR_BYTES.fetch_add(*n as u32, Relaxed);
    }
    done
}

fn cycles() -> u32 {
    let count: u32;
    // SAFETY: reads the core's cycle counter
    unsafe { core::arch::asm!("rsr.ccount {0}", out(reg) count, options(nomem, nostack)) };
    count
}

fn core() -> usize {
    esp_hal::system::Cpu::current() as usize
}

struct Tracer;

rtos_trace::global_trace! {Tracer}

impl rtos_trace::RtosTrace for Tracer {
    fn system_idle() {
        // The scheduler says so every time it runs and finds nothing to do, also when the core
        // was idle already (an interrupt that woke no thread of this core): the idle stretch
        // goes on. (Starting it again there lost the time before, and the per-second lines
        // read a core 0 that was ~90 % idle by the profiler as ~35 % idle.)
        let core = core();
        if !IDLE_ON[core].swap(true, Relaxed) {
            super::trace::idle_begin();
            IDLE_AT[core].store(cycles(), Relaxed);
        }
    }

    fn task_exec_begin(_id: u32) {
        super::trace::idle_end();
        let core = core();
        if IDLE_ON[core].swap(false, Relaxed) {
            IDLE_CYCLES[core]
                .fetch_add(cycles().wrapping_sub(IDLE_AT[core].load(Relaxed)), Relaxed);
        }
    }

    fn start() {}
    fn stop() {}
    fn task_new(_id: u32) {}
    fn task_send_info(_id: u32, _info: rtos_trace::TaskInfo) {}
    fn task_new_stackless(_id: u32, _name: &'static str, _priority: u32) {}
    fn task_terminate(_id: u32) {}
    fn task_exec_end() {}
    fn task_ready_begin(_id: u32) {}
    fn task_ready_end(_id: u32) {}
    fn isr_enter() {}
    fn isr_exit() {}
    fn isr_exit_to_scheduler() {}
    fn name_marker(_id: u32, _name: &'static str) {}
    fn marker(_id: u32) {}
    fn marker_begin(_id: u32) {}
    fn marker_end(_id: u32) {}
}
