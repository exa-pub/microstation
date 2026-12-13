//! A periodic interrupt for each core, whatever else is going on.
//!
//! ESP32 chip revisions 3.0 and 3.1 can stop both cores in a memory access through the cache
//! (errata "live lock": requests of three of the four instruction/data buses miss in the same
//! cache set at the same time; ESP-IDF: CONFIG_ESP32_ECO3_CACHE_LOCK_FIX, on by default with
//! PSRAM on two cores). The cores stay there until one of them takes an interrupt. esp-hal
//! 1.2.3 has no workaround (1.3.0 has: esp-rs/esp-hal#6821), and in this firmware the APP core
//! has no interrupt source of its own at all -- every peripheral interrupt and the time base
//! are served by the PRO core -- while the PRO core's time base is a one-shot alarm.
//!
//! This gives each core a timer interrupt every [`PERIOD_MS`]. It ends a live lock that
//! happens while at least one core runs with its interrupts enabled. It does **not** end one
//! that happens while both cores are inside critical sections or interrupt handlers (esp-sync
//! 0.3 masks up to level 5): that one is left to the RTC watchdog, and to the move to esp-hal
//! 1.3.
//!
//! Level 1 on purpose. A level 2 or 3 interrupt can land inside esp-rtos' context switch
//! (which runs at level 1), and esp-rtos 0.4.0 must not be delayed there while a thread that
//! is not pinned to a core exists (esp-rs/esp-hal#6490; the radio's timer thread is such a
//! thread unless esp-radio-rtos-driver is patched). With that thread pinned, level 3 is the
//! better choice: it also reaches a core that is inside a level-1 handler.
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

use esp_hal::{
    handler,
    interrupt::Priority,
    ram,
    time::Duration,
    timer::{
        PeriodicTimer,
        timg::{Timer, TimerGroup},
    },
};

const PERIOD_MS: u64 = 10;

/// Interrupts taken per core (for the status line: both must keep counting).
pub static KICKS: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];

// The handlers run from RAM and touch internal RAM and a peripheral register only: nothing
// that goes through the cache.
#[handler(priority = Priority::Priority1)]
#[ram]
fn kick0() {
    // (what `PeriodicTimer::clear_interrupt` does: acknowledge, and enable the alarm again)
    let tg = esp_hal::peripherals::TIMG1::regs();
    tg.int_clr().write(|w| w.t(0).clear_bit_by_one());
    tg.t(0).config().modify(|_, w| w.alarm_en().set_bit());
    KICKS[0].fetch_add(1, Relaxed);
}

#[handler(priority = Priority::Priority1)]
#[ram]
fn kick1() {
    // (what `PeriodicTimer::clear_interrupt` does: acknowledge, and enable the alarm again)
    let tg = esp_hal::peripherals::TIMG1::regs();
    tg.int_clr().write(|w| w.t(1).clear_bit_by_one());
    tg.t(1).config().modify(|_, w| w.alarm_en().set_bit());
    KICKS[1].fetch_add(1, Relaxed);
}

/// The two timers of TIMG1 (call once, on the PRO core, before the second core starts).
pub fn timers() -> (Timer<'static>, Timer<'static>) {
    // SAFETY: nothing else in this firmware uses TIMG1 (the profiler is not built together
    // with this: see `main`)
    let tg = TimerGroup::new(unsafe { esp_hal::peripherals::TIMG1::steal() });
    (tg.timer0, tg.timer1)
}

/// Start the interrupt of the core this is called on (the handler is bound to that core).
pub fn start(core: usize, timer: Timer<'static>) {
    let mut t = PeriodicTimer::new(timer);
    t.set_interrupt_handler(if core == 0 { kick0 } else { kick1 });
    // (the two cores a few hundred microseconds apart, so that they do not leave their
    // handlers into the same access together)
    let _ = t.start(Duration::from_micros(PERIOD_MS * 1000 + core as u64 * 317));
    t.listen();
    // (the driver object is not needed again — the handlers acknowledge through the register
    // — and dropping it stops nothing: it has no `Drop`)
    let _ = t;
}
