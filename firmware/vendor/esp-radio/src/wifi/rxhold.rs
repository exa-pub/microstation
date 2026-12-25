//! Station bring-up (`station-trace`): hold the station's receive path at scheduled times — an
//! experiment on 802.11 flow control (does the radio still acknowledge what arrives while
//! nothing drains its receive descriptors, and what does the access point do about it).
//!
//! Two kinds of hold, on one schedule (`COUNT` holds of `LEN` µs, one every `PERIOD` µs from
//! `START`, on esp-hal's clock):
//!
//! * [`STALL`]: the WiFi library's own thread (the one it creates as "wifi"/"ppTask") is put to
//!   sleep when it next comes back to wait for work, for `LEN` µs. It holds no lock there and
//!   interrupts stay on: the MAC keeps receiving into its DMA descriptors and the interrupt
//!   handler keeps posting to the thread's queue, but nothing recycles a descriptor and nothing
//!   is handed up. While it sleeps the descriptor list the MAC fills is sampled every
//!   [`SAMPLE_US`].
//! * [`DROP`]: the library runs as usual and our receive callback drops every frame it is handed
//!   (the control: frames lost after the radio acknowledged them).
//!
//! What happened in each hold is kept in [`REC`] (written by the thread that held, read by the
//! console afterwards), and marked in the station's timeline trace (`MARK` with x 0x4801 / 0x4802
//! at a stall's start / end, 0x4803 at a drop hold's first frame; a = the hold's number, b = its
//! start / end on esp-hal's clock).
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering::Relaxed};

/// No hold.
pub const OFF: u32 = 0;
/// Holds stall the WiFi library's thread.
pub const STALL: u32 = 1;
/// Holds drop what the library hands up.
pub const DROP: u32 = 2;

/// [`OFF`], [`STALL`] or [`DROP`].
pub static MODE: AtomicU32 = AtomicU32::new(OFF);
/// esp-hal clock (low 32 bits of the microseconds) of the first hold.
pub static START: AtomicU32 = AtomicU32::new(0);
/// Length of a hold, µs.
pub static LEN: AtomicU32 = AtomicU32::new(0);
/// From one hold's start to the next, µs.
pub static PERIOD: AtomicU32 = AtomicU32::new(1);
/// Number of holds.
pub static COUNT: AtomicU32 = AtomicU32::new(0);

/// The WiFi library's thread (set when it is created).
static WIFI_TASK: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

/// Holds that can be recorded.
pub const MAX_HOLDS: usize = 64;
/// Interval at which the descriptor list is sampled during a stall.
pub const SAMPLE_US: u32 = 250;

/// Per hold: [0] start, [1] end (esp-hal µs, low 32 bits; 0: not held), [2] free descriptors at
/// the start, [3] fewest free during the hold, [4] µs after the start when the fewest were first
/// seen, [5] free at the end, [6] events waiting in the thread's queue at the end, [7] frames
/// dropped (DROP) / samples taken (STALL).
pub static REC: [[AtomicU32; 8]; MAX_HOLDS] =
    [const { [const { AtomicU32::new(0) }; 8] }; MAX_HOLDS];

fn clock() -> u32 {
    esp_hal::time::Instant::now()
        .duration_since_epoch()
        .as_micros() as u32
}

/// `common_task_create`: remembers the library's thread.
pub(crate) fn task_created(name: &str, task: *mut ()) {
    if name == "wifi" || name == "ppTask" {
        WIFI_TASK.store(task, Relaxed);
    }
}

/// Is the library's thread known?
pub fn wifi_task_known() -> bool {
    !WIFI_TASK.load(Relaxed).is_null()
}

/// Arms a schedule (clears the records).
pub fn arm(mode: u32, start: u32, len_us: u32, period_us: u32, count: u32) {
    MODE.store(OFF, Relaxed);
    for r in REC.iter() {
        for v in r.iter() {
            v.store(0, Relaxed);
        }
    }
    START.store(start, Relaxed);
    LEN.store(len_us, Relaxed);
    PERIOD.store(period_us.max(len_us + 1), Relaxed);
    COUNT.store(count.min(MAX_HOLDS as u32), Relaxed);
    MODE.store(mode, Relaxed);
}

/// The hold `now` falls into, if any: (index, its scheduled start). `span`: how long after
/// its scheduled start a hold may begin.
fn window(now: u32, span: u32) -> Option<(usize, u32)> {
    let start = START.load(Relaxed);
    let rel = now.wrapping_sub(start);
    if rel as i32 <= 0 {
        return None;
    }
    let period = PERIOD.load(Relaxed);
    let k = rel / period;
    if k >= COUNT.load(Relaxed) || rel % period >= span {
        return None;
    }
    Some((k as usize, start.wrapping_add(k * period)))
}

const MAC: usize = 0x3FF7_3000;
/// Register of the descriptor the MAC fills next (low 20 bits of its address).
const RX_NEXT: usize = MAC + 0x08c;

fn reg(addr: usize) -> u32 {
    // SAFETY: a register of the WiFi MAC; reading it has no side effect
    unsafe { (addr as *const u32).read_volatile() }
}

fn dram(addr: u32) -> bool {
    (0x3FFA_E000..0x4000_0000).contains(&addr) && addr & 3 == 0
}

/// The descriptors the MAC can still fill: from the one it fills next along the list, those
/// that do not hold a frame (`has_data`, bit 30, clear). Descriptor: word 0
/// `size:12 length:12 _:6 has_data:1 owner:1`, word 1 buffer, word 2 next (esp32-open-mac).
/// Also returns the length of the list from there.
///
/// Only the ESP32's: on another chip the register is not there, and every descriptor counts as free.
pub fn free_descriptors() -> (u32, u32) {
    if cfg!(not(esp32)) {
        return (u32::MAX, 0);
    }
    let mut d = reg(RX_NEXT);
    if d != 0 {
        d |= 0x3FF0_0000;
    }
    let (mut free, mut len) = (0, 0);
    while dram(d) && len < 64 {
        // SAFETY: a descriptor of the MAC's receive list in internal RAM (checked above);
        // reading it has no side effect
        let (w0, next) = unsafe {
            (
                (d as *const u32).read_volatile(),
                ((d + 8) as *const u32).read_volatile(),
            )
        };
        len += 1;
        if w0 & (1 << 30) == 0 {
            free += 1;
        }
        d = next;
    }
    (free, len)
}

/// Raw view for the console: (next register, last register, base register, the first 16
/// descriptors' word 0 from `next` on).
pub fn ring_raw() -> (u32, u32, u32, [u32; 16]) {
    let mut words = [0u32; 16];
    if cfg!(not(esp32)) {
        return (0, 0, 0, words);
    }
    let mut d = reg(RX_NEXT);
    if d != 0 {
        d |= 0x3FF0_0000;
    }
    for w in words.iter_mut() {
        if !dram(d) {
            break;
        }
        // SAFETY: as in `free_descriptors`
        unsafe {
            *w = (d as *const u32).read_volatile();
            d = ((d + 8) as *const u32).read_volatile();
        }
    }
    (reg(RX_NEXT), reg(MAC + 0x090), reg(MAC + 0x088), words)
}

/// `queue_receive`: the calling thread is about to wait for work. If it is the library's thread
/// and a stall is due, it sleeps first. `waiting` counts the events in the queue it waits on.
pub(crate) fn on_wait(waiting: impl Fn() -> usize) {
    if MODE.load(Relaxed) != STALL {
        return;
    }
    let me = crate::preempt::current_task().as_ptr().cast::<()>();
    if me != WIFI_TASK.load(Relaxed) {
        return;
    }
    let t0 = clock();
    // (a stall begins at the thread's first wait after its scheduled start — within half a
    // period — and lasts LEN from there: a short one is not missed while the thread is busy)
    let Some((k, _)) = window(t0, PERIOD.load(Relaxed) / 2) else {
        return;
    };
    let rec = &REC[k];
    if rec[0].load(Relaxed) != 0 {
        return;
    }
    rec[0].store(t0, Relaxed);
    tracehook::ev(tracehook::kind::MARK, 0x4801, k as u32, t0, 0);
    let len = LEN.load(Relaxed);
    let (free0, _) = free_descriptors();
    let (mut least, mut least_at, mut samples) = (free0, 0, 0);
    loop {
        let el = clock().wrapping_sub(t0);
        if el >= len {
            break;
        }
        crate::preempt::usleep(SAMPLE_US.min(len - el));
        let (free, _) = free_descriptors();
        samples += 1;
        if free < least {
            least = free;
            least_at = clock().wrapping_sub(t0);
        }
    }
    let (free1, _) = free_descriptors();
    let t1 = clock();
    rec[2].store(free0, Relaxed);
    rec[3].store(least, Relaxed);
    rec[4].store(least_at, Relaxed);
    rec[5].store(free1, Relaxed);
    rec[6].store(waiting() as u32, Relaxed);
    rec[7].store(samples, Relaxed);
    rec[1].store(t1, Relaxed);
    tracehook::ev(tracehook::kind::MARK, 0x4802, k as u32, t1, least);
}

/// `recv_cb_sta`: drop this frame (a DROP hold is on)?
pub(crate) fn drop_now() -> bool {
    if MODE.load(Relaxed) != DROP {
        return false;
    }
    let now = clock();
    let Some((k, sched)) = window(now, LEN.load(Relaxed)) else {
        return false;
    };
    let rec = &REC[k];
    if rec[0].load(Relaxed) == 0 {
        rec[0].store(sched, Relaxed);
        rec[1].store(sched.wrapping_add(LEN.load(Relaxed)), Relaxed);
        tracehook::ev(tracehook::kind::MARK, 0x4803, k as u32, sched, 0);
    }
    rec[7].fetch_add(1, Relaxed);
    true
}

// ---- the backpressure holds of `rxpace` and the receive path, counted (bring-up)

/// `rxpace` holds by length: < 1, < 2, < 5, < 10 ms, ≥ 10 ms ended by room, ran out the limit.
pub static PACE_HIST: [AtomicU32; 6] = [const { AtomicU32::new(0) }; 6];
/// `rxpace` holds in which the receive descriptors ran out (fewest free ≤ 1): the access point
/// met a full ring and got no block-ack.
pub static PACE_RING_FULL: AtomicU32 = AtomicU32::new(0);
/// `rxpace` holds that began while the stack's frames to send filled the radio's send queue.
pub static PACE_TX_FULL: AtomicU32 = AtomicU32::new(0);
/// "Sent" callbacks of the library while one of its threads was held by `rxpace`.
pub static PACE_TX_DONE: AtomicU32 = AtomicU32::new(0);
/// The most frames the library handed up between two waits of its thread.
pub static RX_PER_WAKE_MAX: AtomicU32 = AtomicU32::new(0);
/// TCP segments with data received.
pub static RX_SEGS: AtomicU32 = AtomicU32::new(0);
/// Of them, those that began below the highest sequence seen on their connection (sent again
/// by the peer).
pub static RX_RETX: AtomicU32 = AtomicU32::new(0);

/// Frames the stack took during `rxpace` holds / during holds that ran out the limit.
pub static PACE_TOOK: AtomicU32 = AtomicU32::new(0);
/// See [`PACE_TOOK`].
pub static PACE_TOOK_FALLBACK: AtomicU32 = AtomicU32::new(0);
static TOOK_NOW: AtomicU32 = AtomicU32::new(0);

static PACING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static PACE_LEAST: AtomicU32 = AtomicU32::new(0);
static RX_SINCE_WAIT: AtomicU32 = AtomicU32::new(0);
/// Per connection (by its port here, `port % 4`): the port, the highest sequence end seen.
static SEQ_PORT: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
static SEQ_END: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];

/// `rxpace::on_wait`: a hold begins.
pub(crate) fn pace_begin(t0: u32) {
    TOOK_NOW.store(0, Relaxed);
    PACING.store(true, Relaxed);
    PACE_LEAST.store(free_descriptors().0, Relaxed);
    let inflight = super::WIFI_TX_INFLIGHT.load(Relaxed);
    if inflight >= super::TX_QUEUE_SIZE.load(Relaxed) {
        PACE_TX_FULL.fetch_add(1, Relaxed);
    }
    tracehook::ev(tracehook::kind::MARK, 0x4811, inflight as u32, t0, 0);
}

/// `rxpace::on_wait`: a step of a hold (samples the descriptors).
pub(crate) fn pace_step() {
    PACE_LEAST.fetch_min(free_descriptors().0, Relaxed);
}

/// `rxpace::on_wait`: a hold ends after `us`.
pub(crate) fn pace_end(t0: u32, us: u32, fallback: bool) {
    PACING.store(false, Relaxed);
    let took = TOOK_NOW.load(Relaxed);
    PACE_TOOK.fetch_add(took, Relaxed);
    if fallback {
        PACE_TOOK_FALLBACK.fetch_add(took, Relaxed);
    }
    let least = PACE_LEAST.load(Relaxed);
    if least <= 1 {
        PACE_RING_FULL.fetch_add(1, Relaxed);
    }
    let i = match us {
        _ if fallback => 5,
        0..1000 => 0,
        1000..2000 => 1,
        2000..5000 => 2,
        5000..10000 => 3,
        _ => 4,
    };
    PACE_HIST[i].fetch_add(1, Relaxed);
    tracehook::ev(
        tracehook::kind::MARK,
        0x4812,
        least,
        t0.wrapping_add(us),
        us,
    );
}

/// `consume_token`: the stack took a frame.
pub(crate) fn took() {
    if PACING.load(Relaxed) {
        TOOK_NOW.fetch_add(1, Relaxed);
    }
}

/// `esp_wifi_tx_done_cb`.
pub(crate) fn tx_done() {
    if PACING.load(Relaxed) {
        PACE_TX_DONE.fetch_add(1, Relaxed);
    }
}

/// `queue_receive`: if the caller is the library's thread, a wait of it.
pub(crate) fn wait_seen() {
    if crate::preempt::current_task().as_ptr().cast::<()>() == WIFI_TASK.load(Relaxed) {
        RX_PER_WAKE_MAX.fetch_max(RX_SINCE_WAIT.swap(0, Relaxed), Relaxed);
    }
}

/// `recv_cb_sta`: a frame handed up (in the library's thread).
pub(crate) fn rx_frame(frame: &[u8]) {
    RX_SINCE_WAIT.fetch_add(1, Relaxed);
    let Some((_, dst, seq, _, _, payload, flags, _)) = super::trace_tcp(frame) else {
        return;
    };
    if payload == 0 || flags & 0x02 != 0 {
        return;
    }
    RX_SEGS.fetch_add(1, Relaxed);
    let i = usize::from(dst) % 4;
    let end = seq.wrapping_add(u32::from(payload));
    if SEQ_PORT[i].swap(u32::from(dst), Relaxed) != u32::from(dst) {
        SEQ_END[i].store(end, Relaxed);
        return;
    }
    let high = SEQ_END[i].load(Relaxed);
    if (seq.wrapping_sub(high) as i32) < 0 {
        RX_RETX.fetch_add(1, Relaxed);
    }
    if (end.wrapping_sub(high) as i32) > 0 {
        SEQ_END[i].store(end, Relaxed);
    }
}
