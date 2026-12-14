//! A timeline of the bot's audio on its way from the radio to the speaker, and of
//! what both cores do meanwhile (`trace on` / `trace stop` / `trace dump` on the console).
//!
//! The trace points are `tracehook::ev` calls in the radio driver (vendored esp-radio), the
//! socket and TLS wrappers (`net/tls.rs`), the call's session and the speech fetch
//! (grokvoice), the playout pumps (convo, station), the speaker's driver and the microphone's
//! path. Each writes a record of 20 bytes into one ring in PSRAM: time in microseconds since
//! the trace was armed (esp-hal's clock, the same for both cores), core, kind, three numbers
//! (`tracehook::kind` says what they mean). One lock (a critical section: interrupts off on
//! this core and a spinlock between the cores) guards the ring's position; the position and
//! the flags are in internal RAM, the records in PSRAM (docs/architecture.md: no atomics in
//! PSRAM shared by the cores).
//!
//! Besides the records: how long each core was idle in every 10 ms since the trace was armed
//! (the scheduler's idle hook, `netstat::Tracer`), one array per core, each written only by
//! its own core.
//!
//! The ring keeps the newest records when it is full; it stops by itself after the time given
//! to `trace on`. Disarmed, a trace point costs a call and one load.
use alloc::boxed::Box;
use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering::Relaxed};

use embassy_sync::blocking_mutex::{Mutex, raw::CriticalSectionRawMutex};

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Rec {
    t: u32,
    kind: u8,
    core: u8,
    x: u16,
    a: u32,
    b: u32,
    c: u32,
}

struct Ring {
    recs: Box<[Rec]>,
    /// Records written since the trace was armed (the ring holds the last `recs.len()`).
    n: usize,
}

static RING: Mutex<CriticalSectionRawMutex, RefCell<Option<Ring>>> = Mutex::new(RefCell::new(None));
static ARMED: AtomicBool = AtomicBool::new(false);
/// esp-hal's clock (low 32 bits of the microseconds) when the trace was armed.
static T0: AtomicU32 = AtomicU32::new(0);
/// The trace stops by itself this many microseconds after it was armed.
static UNTIL: AtomicU32 = AtomicU32::new(0);
/// Idle microseconds per 10 ms bucket: `IDLE_BUCKETS` for core 0, then as many for core 1.
static IDLE: AtomicPtr<u16> = AtomicPtr::new(core::ptr::null_mut());
const IDLE_BUCKETS: usize = 6000;
/// Per core: idle since (trace time + 1), 0 while not idle.
static IDLE_SINCE: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
static IDLE_MEM: Mutex<CriticalSectionRawMutex, RefCell<Option<Box<[u16]>>>> =
    Mutex::new(RefCell::new(None));

fn clock() -> u32 {
    esp_hal::time::Instant::now()
        .duration_since_epoch()
        .as_micros() as u32
}

fn core() -> usize {
    esp_hal::system::Cpu::current() as usize
}

/// Microseconds since the trace was armed, plus one (0 means "not armed").
#[inline]
fn rel() -> u32 {
    clock().wrapping_sub(T0.load(Relaxed)).wrapping_add(1)
}

#[unsafe(no_mangle)]
pub fn station_trace_now() -> u32 {
    if !ARMED.load(Relaxed) {
        return 0;
    }
    rel()
}

#[unsafe(no_mangle)]
pub fn station_trace_ev(kind: u8, x: u16, a: u32, b: u32, c: u32) {
    super::callcap::event(kind, x, a, b, c);
    if !ARMED.load(Relaxed) {
        return;
    }
    let t = rel();
    if t > UNTIL.load(Relaxed) {
        ARMED.store(false, Relaxed);
        return;
    }
    let rec = Rec {
        t,
        kind,
        core: core() as u8,
        x,
        a,
        b,
        c,
    };
    RING.lock(|r| {
        if let Some(ring) = r.borrow_mut().as_mut() {
            let len = ring.recs.len();
            ring.recs[ring.n % len] = rec;
            ring.n += 1;
        }
    });
}

/// The scheduler's idle hook (`netstat::Tracer`): this core enters its idle loop.
pub fn idle_begin() {
    if ARMED.load(Relaxed) {
        IDLE_SINCE[core()].store(rel(), Relaxed);
    }
}

/// The scheduler's hook: this core runs a thread again.
pub fn idle_end() {
    let core = core();
    let since = IDLE_SINCE[core].swap(0, Relaxed);
    if since == 0 || !ARMED.load(Relaxed) {
        return;
    }
    let base = IDLE.load(Relaxed);
    if base.is_null() {
        return;
    }
    let (mut from, to) = (since - 1, rel() - 1);
    while from < to {
        let bucket = (from / 10_000) as usize;
        if bucket >= IDLE_BUCKETS {
            break;
        }
        let end = ((bucket as u32 + 1) * 10_000).min(to);
        // SAFETY: inside the block of 2 × IDLE_BUCKETS reserved in `arm`; the half of this
        // core is written by this core only, and the block is freed only after `IDLE` is null
        // and the trace disarmed
        unsafe {
            let cell = base.add(core * IDLE_BUCKETS + bucket);
            *cell = (*cell).saturating_add((end - from) as u16);
        }
        from = end;
    }
}

/// `trace on SECS RECORDS`: a new trace (the previous one is dropped).
pub fn arm(secs: u32, records: usize) -> bool {
    ARMED.store(false, Relaxed);
    IDLE.store(core::ptr::null_mut(), Relaxed);
    RING.lock(|r| *r.borrow_mut() = None);
    IDLE_MEM.lock(|m| *m.borrow_mut() = None);
    let mut recs = alloc::vec::Vec::new();
    let mut idle = alloc::vec::Vec::new();
    if recs.try_reserve_exact(records).is_err() || idle.try_reserve_exact(2 * IDLE_BUCKETS).is_err()
    {
        return false;
    }
    recs.resize(records, Rec::default());
    idle.resize(2 * IDLE_BUCKETS, 0u16);
    let mut idle = idle.into_boxed_slice();
    IDLE.store(idle.as_mut_ptr(), Relaxed);
    IDLE_MEM.lock(|m| *m.borrow_mut() = Some(idle));
    RING.lock(|r| {
        *r.borrow_mut() = Some(Ring {
            recs: recs.into_boxed_slice(),
            n: 0,
        })
    });
    IDLE_SINCE[0].store(0, Relaxed);
    IDLE_SINCE[1].store(0, Relaxed);
    UNTIL.store(secs.saturating_mul(1_000_000), Relaxed);
    T0.store(clock(), Relaxed);
    ARMED.store(true, Relaxed);
    true
}

/// Stops recording; the trace stays for `dump`. Returns (records written, records kept,
/// microseconds since armed).
pub fn stop() -> (usize, usize, u32) {
    let t = rel();
    ARMED.store(false, Relaxed);
    RING.lock(|r| {
        r.borrow()
            .as_ref()
            .map_or((0, 0, t), |ring| (ring.n, ring.n.min(ring.recs.len()), t))
    })
}

/// Prints the trace (`#T` records, `#I` idle buckets, base64) and frees it.
pub async fn dump() {
    ARMED.store(false, Relaxed);
    IDLE.store(core::ptr::null_mut(), Relaxed);
    let ring = RING.lock(|r| r.borrow_mut().take());
    let idle = IDLE_MEM.lock(|m| m.borrow_mut().take());
    let Some(ring) = ring else {
        log::warn!("trace: nothing to dump");
        return;
    };
    let len = ring.recs.len();
    let kept = ring.n.min(len);
    let last = ring.recs.get((ring.n + len - 1) % len).map_or(0, |r| r.t);
    esp_println::println!(
        "#T0 records {} kept {kept} size {} last_us {last}",
        ring.n,
        core::mem::size_of::<Rec>()
    );
    let first = ring.n - kept;
    let bytes = (first..ring.n).flat_map(|i| {
        let r = ring.recs[i % len];
        let mut b = [0u8; 20];
        b[0..4].copy_from_slice(&r.t.to_le_bytes());
        b[4] = r.kind;
        b[5] = r.core;
        b[6..8].copy_from_slice(&r.x.to_le_bytes());
        b[8..12].copy_from_slice(&r.a.to_le_bytes());
        b[12..16].copy_from_slice(&r.b.to_le_bytes());
        b[16..20].copy_from_slice(&r.c.to_le_bytes());
        b
    });
    super::dump_b64("#T", bytes).await;
    if let Some(idle) = idle {
        // only the buckets up to the last record
        let n = ((last / 10_000) as usize + 1).min(IDLE_BUCKETS);
        esp_println::println!("#I0 buckets {n} per core");
        let bytes = idle[..n]
            .iter()
            .chain(idle[IDLE_BUCKETS..IDLE_BUCKETS + n].iter())
            .flat_map(|v| v.to_le_bytes());
        super::dump_b64("#I", bytes).await;
    }
    drop(ring);
}

/// A copy of what the speaker's driver hands to I2S (`spkrec SECS`): the samples after the
/// volume, mono, at the playback's rate.
pub mod spk {
    use super::*;

    static ARMED: AtomicBool = AtomicBool::new(false);
    static BUF: Mutex<CriticalSectionRawMutex, RefCell<(alloc::vec::Vec<i16>, u32)>> =
        Mutex::new(RefCell::new((alloc::vec::Vec::new(), 0)));

    pub fn arm(samples: usize) -> bool {
        let mut v = alloc::vec::Vec::new();
        if v.try_reserve_exact(samples).is_err() {
            return false;
        }
        BUF.lock(|b| *b.borrow_mut() = (v, 0));
        ARMED.store(true, Relaxed);
        true
    }

    pub fn armed() -> bool {
        ARMED.load(Relaxed)
    }

    /// Called by the speaker's driver with what goes to I2S (the Core2's).
    #[cfg_attr(not(feature = "board-core2-v13"), allow(dead_code))]
    pub fn feed(pcm: impl Iterator<Item = i16>, rate: u32) {
        if !ARMED.load(Relaxed) {
            return;
        }
        BUF.lock(|b| {
            let mut b = b.borrow_mut();
            b.1 = rate;
            let room = b.0.capacity() - b.0.len();
            b.0.extend(pcm.take(room));
            if b.0.len() == b.0.capacity() {
                ARMED.store(false, Relaxed);
            }
        });
    }

    pub fn take() -> (alloc::vec::Vec<i16>, u32) {
        ARMED.store(false, Relaxed);
        BUF.lock(|b| core::mem::take(&mut *b.borrow_mut()))
    }
}
