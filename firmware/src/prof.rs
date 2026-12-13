//! A sampling profiler for the emulator (cargo feature `prof`; never part of a release image:
//! two timer interrupts, and 128 kB of PSRAM once a capture was started — which the interrupt
//! writes to, so nothing may write the flash during a capture).
//!
//! **Not for real boards.** A build with this feature is unstable on silicon: five panics
//! inside esp-rtos / esp-hal and one silent hang in about 1.5 hours on a Core2, none without
//! it. The 1 kHz level-3 interrupts on both cores are the condition under which esp-rtos
//! 0.4.0 corrupts a context switch (esp-rs/esp-hal#6490, docs/development.md). Never ship or
//! soak such a build.
//!
//! One timer of TIMG1 per core fires every 997 µs at interrupt level 3 and writes down where
//! the core was (`EPC3`). `prof` on the console starts a capture of 16384 samples per core,
//! `prof dump` prints what was captured; `firmware/prof.py` turns the log into a table of
//! functions with the ELF of the same build. Code that runs with interrupts masked (critical
//! sections) is charged to the instruction that unmasks them.
use core::cell::RefCell;
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use critical_section::Mutex;
use esp_hal::{
    Blocking, handler,
    interrupt::Priority,
    time::Duration,
    timer::{
        PeriodicTimer,
        timg::{Timer, TimerGroup},
    },
};

pub const SAMPLES: usize = 16384;

/// `2 * SAMPLES` words, allocated at the first capture.
static BUF: AtomicPtr<u32> = AtomicPtr::new(core::ptr::null_mut());
/// Next free slot per core; `SAMPLES` = not capturing.
static AT: [AtomicUsize; 2] = [AtomicUsize::new(SAMPLES), AtomicUsize::new(SAMPLES)];
static TIMERS: [Mutex<RefCell<Option<PeriodicTimer<'static, Blocking>>>>; 2] = [
    Mutex::new(RefCell::new(None)),
    Mutex::new(RefCell::new(None)),
];

#[inline(always)]
fn sample(core: usize) {
    let pc: u32;
    // SAFETY: reads a special register
    unsafe { core::arch::asm!("rsr.epc3 {0}", out(reg) pc, options(nomem, nostack)) };
    critical_section::with(|cs| {
        if let Some(t) = TIMERS[core].borrow_ref_mut(cs).as_mut() {
            t.clear_interrupt();
        }
    });
    let i = AT[core].load(Ordering::Relaxed);
    let buf = BUF.load(Ordering::Relaxed);
    if i < SAMPLES && !buf.is_null() {
        // SAFETY: inside the allocation; one writer per core
        unsafe { buf.add(core * SAMPLES + i).write_volatile(pc) };
        AT[core].store(i + 1, Ordering::Relaxed);
    }
}

#[handler(priority = Priority::Priority3)]
fn tick0() {
    sample(0)
}

#[handler(priority = Priority::Priority3)]
fn tick1() {
    sample(1)
}

/// The two timers (call once, on the PRO core, before the second core starts).
pub fn timers() -> (Timer<'static>, Timer<'static>) {
    // SAFETY: nothing else in this firmware uses TIMG1
    let tg = TimerGroup::new(unsafe { esp_hal::peripherals::TIMG1::steal() });
    (tg.timer0, tg.timer1)
}

/// Start sampling the core this is called on.
pub fn start(core: usize, timer: Timer<'static>) {
    let mut t = PeriodicTimer::new(timer);
    t.set_interrupt_handler(if core == 0 { tick0 } else { tick1 });
    t.start(Duration::from_micros(997)).unwrap();
    t.listen();
    critical_section::with(|cs| TIMERS[core].borrow_ref_mut(cs).replace(t));
    log::info!("prof: sampling core {core} every 997 us");
}

/// Begin a capture on both cores — unless one is running: the console's `prof` typed during
/// `scall` is read only when the imitation has ended (the console runs it), and restarting
/// there threw away the capture `scall` had armed at its tap and kept the idle seconds after
/// it (every such capture read 89–94 % idle for that reason).
pub fn arm() {
    let running = AT[0]
        .load(Ordering::Relaxed)
        .max(AT[1].load(Ordering::Relaxed));
    if running < SAMPLES && !BUF.load(Ordering::Relaxed).is_null() {
        log::info!("prof: a capture is running ({running} samples): kept");
        return;
    }
    if BUF.load(Ordering::Relaxed).is_null() {
        BUF.store(
            alloc::vec![0u32; 2 * SAMPLES].leak().as_mut_ptr(),
            Ordering::Relaxed,
        );
    }
    AT[0].store(0, Ordering::Relaxed);
    AT[1].store(0, Ordering::Relaxed);
    log::info!("prof: capturing {SAMPLES} samples per core");
}

/// Print what was captured (and stop the capture).
pub fn dump() {
    for core in 0..2 {
        let n = AT[core].swap(SAMPLES, Ordering::Relaxed).min(SAMPLES);
        let buf = BUF.load(Ordering::Relaxed);
        if buf.is_null() {
            continue;
        }
        log::info!("PROF core {core}: {n} samples");
        let mut line = heapless::String::<160>::new();
        for i in 0..n {
            let _ = core::fmt::write(
                &mut line,
                // SAFETY: inside the allocation; the capture has been stopped
                format_args!(" {:08x}", unsafe {
                    buf.add(core * SAMPLES + i).read_volatile()
                }),
            );
            if i % 16 == 15 || i + 1 == n {
                log::info!("PROF {core}{line}");
                line.clear();
            }
        }
    }
    log::info!("PROF end");
}
