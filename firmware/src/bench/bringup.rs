//! Hardware bring-up commands on the debug console (cargo feature `bringup`; not in a normal
//! build). They make a board testable over the serial port alone, with nobody at the screen:
//!
//! * `tap X Y [MS]`, `swipe X0 Y0 X1 Y1 [MS]`, `key A|B|C [MS]` — synthetic input (the same
//!   queue as the shell's)
//! * `shot` — the framebuffer, run-length encoded, as `#S` hex lines (`tools/hw/shot.py`)
//! * `mic MS [DUMP]` — record through the audio task; statistics of the samples and of the raw
//!   driver words in front of the DC blocker; the first DUMP samples as `#M` hex lines
//! * `rec SECONDS` — what the sound receiver is fed while its screen is open, as `#P` base64
//!   lines, with the receiver's numbers once a second (`sonic: diag ...`) and the capture
//!   overruns; `baud N` changes the rate of the log and the console (dumps at 921600)
//! * `sonicrx [SSID]` / `sonicstop` — a sound-receiver session without the app (nothing is
//!   joined when a password arrives; its URL is in the log), for transfer statistics
//! * `sonictx VOLUME RATE URL PASSWORD [SEED]` — be the phone: encrypt and modulate the password for
//!   the session with that URL as the web page does and play it (the page's default sound: the
//!   chime for a URL with `?v=2`, the classic sound for the URL without it); `sweep VOLUME F0 F1 MS`
//! * `tone HZ MS`, `echo HZ MS REC_MS [DUMP]` (tone, then record what is left of it)
//! * `spk RATE HZ MS` — a tone through the streaming path at RATE (16000 / 24000)
//! * `i2c scan`, `i2c r ADDR REG N`, `i2c w ADDR REG BYTE..` (hex), `axp` (all AXP192 registers)
//! * `reg ADDR [N]`, `regw ADDR VALUE` (hex) — peripheral registers
//! * `psram`, `ptest KB [upper]` (pattern test of a heap block, written and checked on both
//!   cores; `upper`: in the half of the window that the APP CPU's cache serves),
//!   `praw ADDR KB` (the same on an address range)
//! * `memtag [dump]` — the live heap blocks of an image built with `STATION_MEMTAG=1`: bytes
//!   by core and region; `dump`: one `#T PTR SIZE CORE PC..` line each (`tools/hw/memtag.py`
//!   names their owners; `baud 921600` first)
//! * `cbench [RECORDS]` — the record ciphers of TLS and the copies around them, in kB/s on
//!   16 kB records, on the network's core (`cryptobench.rs`)
//! * `fstress ROUNDS` — erase/program/verify 64 KiB of the unused OTA slot per round through
//!   `SafeFlash` while the UI repaints and a PSRAM block is checked on both cores
//! * `rtc`, `rtcset UNIX`, `stack`, `hang 0|1` (stop a core for good: the watchdog's test)
//! * `atom` (reference counts in PSRAM: a million clone/drop pairs of an `Arc` on one core,
//!   then on both at once; the count must be 1 each time) and `livelock SECS [mask]` (both
//!   cores miss in one cache set; passes per second from each core, the watchdog's reset if
//!   they stop): board tests of the esp-hal patches (`docs/decisions/vendored-crates.md`)
//! * `colors` / `colors off` — the colour test picture; `lcd XX [DATA..]` a raw panel command
//! * `join SSID` — then the password as the next line (never echoed or logged)
//! * `clip SAMPLES`, then lines `+ BASE64` (s16le, 16 kHz; each answered `#U bytes`), then
//!   `say [VOLUME]` — a board as loudspeaker: play an uploaded recording (`tools/hw/clip.py`);
//!   `inject [GAIN%]` — the board's own microphone "hears" the uploaded recording: its samples
//!   are added to what the microphone delivers, from the next read on (for a board in a noisy
//!   box, where a loudspeaker next to it is 14 dB above the fans at best);
//!   `inject GAIN ROOM%` leaves only that much of the room (a quiet room made of the bench's
//!   fans), and `GAIN` may be given in tenths of a percent (`5m`);
//!   `inject GAIN ROOM% FROM_MS TO_MS` injects that part of the recording (several questions
//!   in one upload);
//!   `hear SECONDS [STALL_MS] [up]` — record the microphone and dump it as `#P` base64 lines
//!   (`up`: after the conversations' level control);
//!   `vol PERCENT` — the speaker's volume, in RAM only;
//!   `uplink on|off` — the conversations' level control (`callaudio::uplink`);
//!   `wakebot NAME` — "Hey Grok" goes to that bot instead of the main one
//! * `callcap on [SECS]` / `callcap stop` / `callcap dump` — a call's microphone, reference and
//!   events for the host replay bench (`tools/callreplay`; `tools/hw/ws.py capture`)
//! * `redraw [MS]` — whole screens one after another while the microphone records: how long the
//!   audio had to wait for the APP core (`tests/boards.py` sets the limit)
//! * `lag on` / `lag off` — how late each core's executor ran its timers (longest wait, waits
//!   over 20 ms), as a log line once a second while it is on
//! * `warns` — the last warnings and errors of the log, kept in RAM: what went wrong while no
//!   serial cable was connected (attach without resetting the board: `tools/hw/ser.py`);
//!   `reg 3ff48034` is the reset cause of both cores
use alloc::vec::Vec;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};

use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex as Cs, signal::Signal};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};
use station::{
    AudioCmd,
    platform::{InputEvent, Key, Screen, TouchPhase},
};

use crate::{
    SHARED, assemble,
    fb::screen::CrossCoreScreen,
    platform::{flash::SafeFlash, input::EVENTS},
    probe::{clip, dump_b64, lcd},
};

/// What `main` hands over once.
pub struct Ctx {
    pub i2c: &'static assemble::I2cBus,
    pub rtc: assemble::Rtc,
    pub stacks: (usize, usize, usize, usize),
}

static CTX: static_cell::StaticCell<Ctx> = static_cell::StaticCell::new();
static CTX_PTR: core::sync::atomic::AtomicPtr<Ctx> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

pub fn init(ctx: Ctx) {
    CTX_PTR.store(CTX.init(ctx), Relaxed);
}

fn ctx() -> Option<&'static Ctx> {
    // SAFETY: set once from a `StaticCell`, never changed
    unsafe { CTX_PTR.load(Relaxed).as_ref() }
}

fn hex(s: Option<&str>) -> Option<u32> {
    let s = s?;
    u32::from_str_radix(s.trim_start_matches("0x"), 16).ok()
}
/// The sound the page plays by default for `url`: the chime for a link with `?v=2`, the classic
/// sound for one without (what firmware before the chime shows).
fn link_modem(url: &str) -> sonic::Modem {
    sonic::url::parse(url).map_or(sonic::Modem::Chime, |i| i.modems()[0])
}

fn dec(s: Option<&str>) -> Option<u32> {
    s?.parse().ok()
}

/// Lines of hex with a prefix, short enough for the UART FIFO, paced so that the log lock is
/// never held for long.
struct HexOut {
    prefix: &'static str,
    line: heapless::String<80>,
    bytes: usize,
    sum: u32,
}

impl HexOut {
    fn new(prefix: &'static str) -> Self {
        Self {
            prefix,
            line: heapless::String::new(),
            bytes: 0,
            sum: 0,
        }
    }
    async fn push(&mut self, data: &[u8]) {
        for &b in data {
            let _ = write!(self.line, "{b:02x}");
            self.bytes += 1;
            self.sum = self.sum.wrapping_mul(31).wrapping_add(b as u32);
            if self.line.len() >= 72 {
                self.flush().await;
            }
        }
    }
    async fn flush(&mut self) {
        if !self.line.is_empty() {
            esp_println::println!("{} {}", self.prefix, self.line);
            self.line.clear();
            // 80 characters take 7 ms on the wire
            Timer::after(Duration::from_millis(8)).await;
        }
    }
    async fn finish(mut self) {
        self.flush().await;
        esp_println::println!(
            "{} end {} bytes sum {:08x}",
            self.prefix,
            self.bytes,
            self.sum
        );
    }
}

// ---------------------------------------------------------------------------------------------
// the logger: esp-println's format, and the last warnings kept for `warns`

pub mod warns {
    use core::cell::RefCell;
    use core::fmt::Write as _;

    use embassy_sync::blocking_mutex::{Mutex, raw::CriticalSectionRawMutex as Cs};

    type Line = heapless::String<140>;
    static RING: Mutex<Cs, RefCell<heapless::Deque<Line, 24>>> =
        Mutex::new(RefCell::new(heapless::Deque::new()));

    struct Keep;

    impl log::Log for Keep {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }
        fn log(&self, record: &log::Record) {
            let ms = crate::_esp_println_timestamp();
            let (color, level) = match record.level() {
                log::Level::Error => ("\u{1b}[31m", "ERROR"),
                log::Level::Warn => ("\u{1b}[33m", "WARN"),
                _ => ("\u{1b}[32m", "INFO"),
            };
            esp_println::println!("{color}{level} ({ms}) - {}\u{1b}[0m", record.args());
            if record.level() <= log::Level::Warn {
                let mut line = Line::new();
                let _ = write!(line, "{level} ({ms}) - {}", record.args());
                RING.lock(|r| {
                    let mut r = r.borrow_mut();
                    if r.is_full() {
                        r.pop_front();
                    }
                    let _ = r.push_back(line);
                });
            }
        }
        fn flush(&self) {}
    }

    pub fn init_logger() {
        // SAFETY: called once, first thing in `main`, before the second core runs
        unsafe {
            log::set_logger_racy(&Keep).unwrap();
            log::set_max_level_racy(log::LevelFilter::Info);
        }
    }

    pub async fn print() {
        let n = RING.lock(|r| r.borrow().len());
        esp_println::println!(
            "#W {n} warnings kept, now {} ms",
            crate::_esp_println_timestamp()
        );
        for i in 0..n {
            let Some(line) = RING.lock(|r| r.borrow().iter().nth(i).cloned()) else {
                break;
            };
            esp_println::println!("#W {line}");
            embassy_time::Timer::after(embassy_time::Duration::from_millis(15)).await;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// how late the executors run: a timer every 2 ms on each core, and how much later than that
// its task was polled (the time something else on that executor ran without a pause)

pub mod lag {
    use core::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

    use embassy_time::{Duration, Instant, Timer};

    /// Per core: the longest wait in µs, waits over 20 ms, their sum in ms.
    static MAX_US: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
    static OVER_20: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
    static OVER_MS: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
    pub static EVERY_SECOND: AtomicBool = AtomicBool::new(false);

    pub async fn probe(core: usize) -> ! {
        let mut second = Instant::now();
        loop {
            // (only while somebody watches: a timer every 2 ms on each core is 1000 more
            // interrupts a second, and they run on whatever task's stack they hit)
            if !EVERY_SECOND.load(Relaxed) {
                Timer::after(Duration::from_millis(200)).await;
                MAX_US[core].store(0, Relaxed);
                continue;
            }
            let t = Instant::now();
            Timer::after(Duration::from_millis(2)).await;
            let late = t.elapsed().as_micros().saturating_sub(2000) as u32;
            MAX_US[core].fetch_max(late, Relaxed);
            if late >= 20_000 {
                OVER_20[core].fetch_add(1, Relaxed);
                OVER_MS[core].fetch_add(late / 1000, Relaxed);
            }
            if core == 0 && second.elapsed() >= Duration::from_secs(1) {
                second = Instant::now();
                if EVERY_SECOND.load(Relaxed) {
                    report();
                }
            }
        }
    }

    /// One line, and the counters start again.
    pub fn report() {
        let take = |a: &[AtomicU32; 2], i: usize| a[i].swap(0, Relaxed);
        esp_println::println!(
            "#L {} c0 max {} us, over 20 ms: {} ({} ms) | c1 max {} us, over 20 ms: {} ({} ms)",
            crate::_esp_println_timestamp(),
            take(&MAX_US, 0),
            take(&OVER_20, 0),
            take(&OVER_MS, 0),
            take(&MAX_US, 1),
            take(&OVER_20, 1),
            take(&OVER_MS, 1),
        );
    }
}

/// Runs on the PRO core.
#[embassy_executor::task]
pub async fn lag0_task() {
    lag::probe(0).await
}

/// Runs on the APP core.
#[embassy_executor::task]
pub async fn lag1_task() {
    lag::probe(1).await
}

// ---------------------------------------------------------------------------------------------
// the APP core's helper: pattern jobs on PSRAM

#[derive(Clone, Copy)]
struct Job {
    addr: usize,
    words: usize,
    /// check against this seed (0 = do not check)
    check: u32,
    /// then fill with this seed (0 = leave)
    fill: u32,
}

static JOB: Signal<Cs, Job> = Signal::new();
static DONE: Signal<Cs, (u32, usize)> = Signal::new();

#[inline(always)]
fn pat(seed: u32, i: usize) -> u32 {
    let x = (i as u32).wrapping_mul(0x9E37_79B9) ^ seed;
    x ^ (x >> 15) ^ (x << 7)
}

fn do_job(j: Job) -> (u32, usize) {
    let p = j.addr as *mut u32;
    let (mut bad, mut first) = (0u32, 0usize);
    if j.check != 0 {
        for i in 0..j.words {
            // SAFETY: the caller owns the block for the time of the job
            if unsafe { p.add(i).read_volatile() } != pat(j.check, i) {
                if bad == 0 {
                    first = j.addr + i * 4;
                }
                bad += 1;
            }
        }
    }
    if j.fill != 0 {
        for i in 0..j.words {
            unsafe { p.add(i).write_volatile(pat(j.fill, i)) };
        }
    }
    (bad, first)
}

static HANG1: AtomicBool = AtomicBool::new(false);

// ---- `atom` and `livelock`: board tests of the esp-hal patches (docs/decisions/vendored-crates.md)
/// The block whose reference count the APP core is hammering (`atom`); 0 = not now.
static ATOM: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// The PSRAM block both cores work on (`livelock`); 0 = not now.
static LIVE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// Passes of `livelock` per core since the last report.
static LIVE_N: [core::sync::atomic::AtomicU32; 2] = [
    core::sync::atomic::AtomicU32::new(0),
    core::sync::atomic::AtomicU32::new(0),
];
type AtomBlock = [u16; 4096];

/// `n` times: one more owner of the block, one fewer (what `Arc::clone` and a drop do).
fn atom_pairs(p: *const AtomBlock, n: u32) {
    for _ in 0..n {
        // SAFETY: the console command keeps its own `Arc` of the block until both cores are done
        unsafe {
            alloc::sync::Arc::increment_strong_count(p);
            alloc::sync::Arc::decrement_strong_count(p);
        }
    }
}

/// A millisecond of reads and writes of eight PSRAM words 16 KiB apart: the same cache set,
/// more addresses than the cache has ways, so every access misses. Code in flash on purpose.
#[inline(never)]
fn live_burst(base: usize, core: usize) {
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(1) {
        for k in 0..8 {
            let p = (base + k * 16 * 1024) as *mut u32;
            // SAFETY: inside the block the console command holds while `LIVE` is set
            unsafe { p.write_volatile(p.read_volatile().wrapping_add(1)) };
        }
        LIVE_N[core].fetch_add(1, Relaxed);
    }
}
static LOAD_ADDR: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static LOAD_PASSES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static KEYS: AtomicBool = AtomicBool::new(false);

/// Runs on the APP core.
#[embassy_executor::task]
pub async fn core1_task() {
    let mut n = 0u32;
    loop {
        // (`atom`: a million clone/drop pairs while the PRO core does the same)
        let atom = ATOM.load(Relaxed);
        if atom != 0 {
            atom_pairs(atom as *const AtomBlock, 1_000_000);
            ATOM.store(0, Relaxed);
            continue;
        }
        // (`livelock`: this core's half, the other tasks of its executor in between)
        let live = LIVE.load(Relaxed);
        if live != 0 {
            live_burst(live, 1);
            embassy_futures::yield_now().await;
            continue;
        }
        // (`fstress ... load`: this core is kept busy with code from flash and PSRAM traffic,
        // 4 KiB at a time, the other tasks of its executor in between)
        let load = LOAD_ADDR.load(Relaxed) as usize;
        if load != 0 {
            n = n.wrapping_add(1);
            do_job(Job {
                addr: load + (n as usize % 16) * 4096,
                words: 1024,
                check: 0,
                fill: n | 1,
            });
            do_job(Job {
                addr: load + (n as usize % 16) * 4096,
                words: 1024,
                check: n | 1,
                fill: 0,
            });
            LOAD_PASSES.fetch_add(1, Relaxed);
            embassy_futures::yield_now().await;
            if let Ok(j) = JOB.try_take().ok_or(()) {
                DONE.signal(do_job(j));
            }
            continue;
        }
        match with_timeout(Duration::from_millis(200), JOB.wait()).await {
            Ok(j) => DONE.signal(do_job(j)),
            Err(_) if HANG1.load(Relaxed) => loop {
                core::hint::spin_loop();
            },
            Err(_) => {}
        }
    }
}

async fn on_core1(j: Job) -> (u32, usize) {
    DONE.reset();
    JOB.signal(j);
    match with_timeout(Duration::from_secs(20), DONE.wait()).await {
        Ok(r) => r,
        Err(_) => {
            log::warn!("bringup: the APP core did not answer");
            (u32::MAX, 0)
        }
    }
}

/// Fill and check `words` at `addr` from both cores, four passes. Returns the number of bad words.
async fn pattern(addr: usize, words: usize, seed: u32) -> u32 {
    let mut bad = 0;
    let t0 = Instant::now();
    // core 0 writes, core 1 checks and rewrites, core 0 checks and rewrites, core 1 checks
    let (b, f) = do_job(Job {
        addr,
        words,
        check: 0,
        fill: seed,
    });
    let _ = (b, f);
    let (b1, f1) = on_core1(Job {
        addr,
        words,
        check: seed,
        fill: seed + 1,
    })
    .await;
    let (b2, f2) = do_job(Job {
        addr,
        words,
        check: seed + 1,
        fill: seed + 2,
    });
    let (b3, f3) = on_core1(Job {
        addr,
        words,
        check: seed + 2,
        fill: 0,
    })
    .await;
    for (who, b, f) in [
        ("core1 reads core0", b1, f1),
        ("core0 reads core1", b2, f2),
        ("core1 reads core0 again", b3, f3),
    ] {
        if b != 0 {
            log::warn!("bringup: pattern: {who}: {b} bad words, first at {f:#x}");
            bad += b;
        }
    }
    log::info!(
        "bringup: pattern {:#x}+{} KiB: {} bad words, {} ms",
        addr,
        words * 4 / 1024,
        bad,
        t0.elapsed().as_millis()
    );
    bad
}

/// Run a console line if it is a bring-up command.
pub async fn exec(line: &str) -> bool {
    // (WiFi credentials: the console's)
    if crate::join::exec(line) {
        return true;
    }
    let mut w = line.split_ascii_whitespace();
    let Some(cmd) = w.next() else { return false };
    match cmd {
        // the timeline trace (`crate::probe::trace`): `trace on [SECS] [K_RECORDS]`, `trace stop`,
        // `trace dump`, `trace mark N`
        "trace" => match w.next() {
            Some("on") => {
                let secs = dec(w.next()).unwrap_or(30);
                let k = dec(w.next()).unwrap_or(16).clamp(1, 64) as usize;
                if crate::probe::trace::arm(secs, k * 1000) {
                    log::info!("trace: armed for {secs} s, {k}000 records");
                } else {
                    log::warn!("trace: no memory for {k}000 records");
                }
            }
            Some("stop") => {
                let (n, kept, us) = crate::probe::trace::stop();
                log::info!(
                    "trace: stopped after {} ms: {n} records, {kept} kept",
                    us / 1000
                );
            }
            Some("dump") => crate::probe::trace::dump().await,
            Some("mark") => {
                tracehook::ev(tracehook::kind::MARK, 0, dec(w.next()).unwrap_or(0), 0, 0)
            }
            _ => log::warn!("trace on [SECS] [K] | stop | dump | mark N | win EXTRA"),
        },
        // `cpu [SECS]`: each core's idle time over SECS (1..=10: the idle counters are 32-bit
        // cycles), in milliseconds per second (the scheduler's idle hook, `probe::netstat`; on
        // the radio's chips its NET lines take the counters every second)
        "cpu" => {
            use crate::probe::netstat::IDLE_CYCLES;
            let secs = dec(w.next()).unwrap_or(5).clamp(1, 10);
            let idle = || IDLE_CYCLES.each_ref().map(|c| c.load(Relaxed));
            let (i0, c0) = (idle(), crate::chip::cycles());
            Timer::after_secs(secs as u64).await;
            let (i1, c1) = (idle(), crate::chip::cycles());
            let span = c1.wrapping_sub(c0).max(1) as u64;
            let ms = |k: usize| i1[k].wrapping_sub(i0[k]) as u64 * 1000 / span;
            log::info!(
                "cpu: idle core 0 {} ms/s, core 1 {} ms/s over {secs} s",
                ms(0),
                ms(1)
            );
        }
        // a call's capture for the replay bench (`crate::probe::callcap`, `tools/callreplay`):
        // `callcap on [SECS]` (arm before the call; about 70 kB a second of PSRAM),
        // `callcap stop`, `callcap dump` (`#C` lines; `tools/hw/ws.py capture LOG FILE`)
        "callcap" => match w.next() {
            Some("on") => {
                let secs = dec(w.next()).unwrap_or(30).clamp(1, 120) as usize;
                let caps = &assemble::CAPS;
                let call = crate::probe::callcap::Call {
                    mic_rate: 16_000,
                    speaker_rate: 24_000,
                    // (what `station::run` makes of the board for its calls)
                    duplex: if caps.duplex_calls() { 2 } else { 0 },
                    coupling_db: None,
                    // (`CloudConfig::uplink_level` and `convo`'s `mic_chunk_ms`: the defaults)
                    uplink_level: true,
                    frame_ms: 40,
                };
                if crate::probe::callcap::arm(secs * 70_000, &call) {
                    log::info!("callcap: armed for about {secs} s");
                } else {
                    log::warn!("callcap: no memory for {secs} s");
                }
            }
            Some("stop") => {
                let n = crate::probe::callcap::stop();
                log::info!("callcap: stopped, {n} bytes");
            }
            Some("dump") => {
                let cap = crate::probe::callcap::take();
                if cap.is_empty() {
                    log::warn!("callcap: nothing to dump");
                } else {
                    dump_b64("#C", cap.into_iter()).await;
                }
            }
            _ => log::warn!("callcap on [SECS] | stop | dump"),
        },
        // `screen full|dim|low|off`: the backlight's level as the UI's dimming sets it, through
        // the station's backlight job and the board's power (an AMOLED: the panel's WRDISBV)
        "screen" => {
            let level = match w.next() {
                Some("dim") => station::dim::Level::Dim,
                Some("low") => station::dim::Level::Low,
                Some("off") => station::dim::Level::Off,
                _ => station::dim::Level::Full,
            };
            SHARED.screen_level.store(level as u8, Relaxed);
            SHARED.screen_level_changed.signal(());
            log::info!("bringup: screen {level:?}");
        }
        // `quiet on|off`: the UI leaves the level meters and its ticks alone (an A/B of what
        // drawing costs the network core through the shared cache)
        "quiet" => {
            let on = w.next() == Some("on");
            station::ui_task::BRINGUP_QUIET.store(on, Relaxed);
            log::info!("bringup: quiet {}", if on { "on" } else { "off" });
        }
        // `spkrec SECS`: what the speaker's driver hands to I2S, from now, then dumped (#P)
        "spkrec" => {
            let secs = dec(w.next()).unwrap_or(5).clamp(1, 12);
            if !crate::probe::trace::spk::arm(secs as usize * 24_000) {
                log::warn!("bringup: spkrec: no memory");
                return true;
            }
            log::info!("bringup: spkrec: recording {secs} s of the speaker's input");
            let t0 = Instant::now();
            while crate::probe::trace::spk::armed() && t0.elapsed() < Duration::from_secs(60) {
                Timer::after(Duration::from_millis(100)).await;
            }
            let (pcm, rate) = crate::probe::trace::spk::take();
            log::info!("bringup: spkrec: {} samples at {rate} Hz", pcm.len());
            dump_b64("#P", pcm.iter().flat_map(|s| s.to_le_bytes())).await;
        }
        // `tts TEXT`: spoken as a bot's reply to a spoken message is (the speech worker)
        "tts" => {
            let text = line.get(4..).unwrap_or("").trim();
            if SHARED.hooks.try_send(station::Hook::Speak(text.into())).is_ok() {
                log::info!("bringup: tts: {} characters queued", text.chars().count());
            } else {
                log::warn!("bringup: tts: busy, not queued");
            }
        }
        "tap" => {
            let (Some(x), Some(y)) = (dec(w.next()), dec(w.next())) else {
                log::warn!("bringup: tap X Y [MS]");
                return true;
            };
            let ms = dec(w.next()).unwrap_or(60);
            let (x, y) = (x as i16, y as i16);
            EVENTS
                .send((
                    InputEvent::Touch {
                        phase: TouchPhase::Down,
                        x,
                        y,
                    },
                    Instant::now(),
                ))
                .await;
            Timer::after(Duration::from_millis(ms as u64)).await;
            EVENTS
                .send((
                    InputEvent::Touch {
                        phase: TouchPhase::Up,
                        x,
                        y,
                    },
                    Instant::now(),
                ))
                .await;
            log::info!("bringup: tap {x} {y}");
        }
        "swipe" => {
            let (Some(x0), Some(y0), Some(x1), Some(y1)) =
                (dec(w.next()), dec(w.next()), dec(w.next()), dec(w.next()))
            else {
                log::warn!("bringup: swipe X0 Y0 X1 Y1 [MS]");
                return true;
            };
            let ms = dec(w.next()).unwrap_or(300).max(20);
            const STEPS: i32 = 10;
            for i in 0..=STEPS {
                let x = (x0 as i32 + (x1 as i32 - x0 as i32) * i / STEPS) as i16;
                let y = (y0 as i32 + (y1 as i32 - y0 as i32) * i / STEPS) as i16;
                let phase = if i == 0 {
                    TouchPhase::Down
                } else {
                    TouchPhase::Move
                };
                EVENTS
                    .send((InputEvent::Touch { phase, x, y }, Instant::now()))
                    .await;
                Timer::after(Duration::from_millis((ms / STEPS as u32) as u64)).await;
            }
            // (a moment of rest before the finger lifts: a drag, not a fling)
            Timer::after(Duration::from_millis(120)).await;
            let (x, y) = (x1 as i16, y1 as i16);
            EVENTS
                .send((
                    InputEvent::Touch {
                        phase: TouchPhase::Up,
                        x,
                        y,
                    },
                    Instant::now(),
                ))
                .await;
            log::info!("bringup: swipe {x0} {y0} -> {x1} {y1}");
        }
        "key" => {
            let key = match w.next() {
                Some("A" | "a") => Key::A,
                Some("B" | "b") => Key::B,
                Some("C" | "c") => Key::C,
                _ => {
                    log::warn!("bringup: key A|B|C [MS]");
                    return true;
                }
            };
            let ms = dec(w.next()).unwrap_or(60);
            EVENTS
                .send((InputEvent::Key { key, down: true }, Instant::now()))
                .await;
            Timer::after(Duration::from_millis(ms as u64)).await;
            EVENTS
                .send((InputEvent::Key { key, down: false }, Instant::now()))
                .await;
            log::info!("bringup: key {key:?}");
        }
        "shot" => shot().await,
        // stop a core for good (interrupts off, a loop in place): the watchdog must end it
        "hang" => match w.next() {
            Some("0") => {
                log::warn!("bringup: hanging the PRO core now");
                critical_section::with(|_| {
                    loop {
                        core::hint::spin_loop();
                    }
                })
            }
            Some("1") => {
                log::warn!("bringup: hanging the APP core now");
                HANG1.store(true, Relaxed);
            }
            _ => log::warn!("bringup: hang 0|1"),
        },
        "atom" => {
            // T1 (audit F9): does a reference count in PSRAM survive one core, and two?
            let mut v: Vec<u16> = Vec::new();
            if v.try_reserve_exact(4096).is_err() {
                log::warn!("bringup: atom: no memory");
                return true;
            }
            v.resize(4096, 0);
            let Ok(a) = alloc::sync::Arc::<AtomBlock>::try_from(alloc::sync::Arc::<[u16]>::from(v))
            else {
                return true;
            };
            let p = alloc::sync::Arc::as_ptr(&a);
            let psram = (0x3F80_0000..0x3FC0_0000).contains(&(p as usize));
            log::info!(
                "bringup: atom: block and counts at {:#x}{}",
                p as usize,
                if psram {
                    " (PSRAM)"
                } else {
                    ": NOT in PSRAM, the test says nothing"
                }
            );
            atom_pairs(p, 1_000_000);
            log::info!(
                "bringup: atom: one core, 1000000 clone/drop pairs: count {} (must be 1)",
                alloc::sync::Arc::strong_count(&a)
            );
            // the APP core does its million; this core goes on for exactly as long
            ATOM.store(p as usize, Relaxed);
            let mut mine = 0u32;
            while ATOM.load(Relaxed) != 0 {
                atom_pairs(p, 10_000);
                mine += 10_000;
                embassy_futures::yield_now().await;
            }
            log::info!(
                "bringup: atom: both cores at once (1000000 pairs there, {mine} here): count {} (must be 1)",
                alloc::sync::Arc::strong_count(&a)
            );
        }
        "livelock" => {
            // T2 (audit F1): `livelock SECS [mask]`. Expect the counters to stop and the
            // watchdog to reset the board where the erratum bites.
            let secs = dec(w.next()).unwrap_or(10);
            let mask = w.next() == Some("mask");
            let mut v: allocator_api2::vec::Vec<u32, esp_alloc::ExternalMemory> =
                allocator_api2::vec::Vec::new_in(esp_alloc::ExternalMemory);
            if v.try_reserve_exact(32 * 1024).is_err() {
                log::warn!("bringup: livelock: no 128 KiB block in PSRAM");
                return true;
            }
            v.resize(32 * 1024, 0);
            let base = v.as_mut_ptr() as usize;
            log::warn!(
                "bringup: livelock: {secs} s, both cores on eight words 16 KiB apart from {base:#x}{}",
                if mask {
                    ", this core in critical sections of 1 ms"
                } else {
                    ""
                }
            );
            LIVE_N[0].store(0, Relaxed);
            LIVE_N[1].store(0, Relaxed);
            LIVE.store(base, Relaxed);
            for s in 1..=secs {
                let t = Instant::now();
                while t.elapsed() < Duration::from_secs(1) {
                    if mask {
                        critical_section::with(|_| live_burst(base, 0));
                    } else {
                        live_burst(base, 0);
                    }
                    embassy_futures::yield_now().await;
                }
                log::info!(
                    "bringup: livelock: second {s}: {} passes on the PRO core, {} on the APP core",
                    LIVE_N[0].swap(0, Relaxed),
                    LIVE_N[1].swap(0, Relaxed)
                );
            }
            LIVE.store(0, Relaxed);
            // (the APP core is out of the block before it is freed)
            Timer::after(Duration::from_millis(50)).await;
            log::info!("bringup: livelock: done");
        }
        "rec" => rec(dec(w.next()).unwrap_or(10)).await,
        "baud" => {
            let Some(baud) = dec(w.next()).filter(|b| (9600..=2_000_000).contains(b)) else {
                log::warn!("bringup: baud N");
                return true;
            };
            log::info!("bringup: the log and the console change to {baud} baud now");
            Timer::after(Duration::from_millis(50)).await;
            // UART0 clock divider: the APB clock (80 MHz) over the rate, four fraction bits
            let div = (80_000_000u64 * 16 / baud as u64) as u32;
            unsafe { (0x3FF4_0014 as *mut u32).write_volatile((div >> 4) | ((div & 0xf) << 20)) };
        }
        "warns" => warns::print().await,
        // lose the access point as if it had gone (the station connects again)
        "wifikick" => crate::net::wifi::kick(),
        // `dhcp renew`: the lease renewed now, as at T1 (the bench's leases last hours)
        "dhcp" => {
            netrun::ip::renew_now();
            log::info!("dhcp: renewing");
        }
        "mic" => {
            let ms = dec(w.next()).unwrap_or(1000);
            let dump = dec(w.next()).unwrap_or(0) as usize;
            mic(ms, dump).await;
        }
        "redraw" => redraw(dec(w.next()).unwrap_or(1500)).await,
        "tone" => {
            let (hz, ms) = (dec(w.next()).unwrap_or(1000), dec(w.next()).unwrap_or(500));
            tone(hz, ms).await;
        }
        "clip" => {
            let n = dec(w.next()).unwrap_or(0) as usize;
            let mut v = Vec::new();
            if n == 0 || n > 30 * 16_000 || v.try_reserve_exact(n).is_err() {
                log::warn!("bringup: clip SAMPLES (at most 30 s at 16 kHz)");
                return true;
            }
            clip::BUF.lock(|b| *b.borrow_mut() = (v, None));
            esp_println::println!("#U 0");
        }
        "+" => {
            // (no log line: the answer is the acknowledgement the sender waits for)
            let n = clip::BUF.lock(|b| {
                let (pcm, half) = &mut *b.borrow_mut();
                clip::append(pcm, half, w.next().unwrap_or(""));
                pcm.len() * 2 + half.is_some() as usize
            });
            esp_println::println!("#U {n}");
        }
        "say" => {
            let vol = dec(w.next()).unwrap_or(60).min(100) as u8;
            let pcm = clip::BUF.lock(|b| core::mem::take(&mut b.borrow_mut().0));
            log::info!("bringup: say: {} samples at volume {vol}", pcm.len());
            let old = SHARED.volume.swap(vol, Relaxed);
            play_iter(16000, pcm.iter().copied()).await;
            SHARED.volume.store(old, Relaxed);
            clip::BUF.lock(|b| b.borrow_mut().0 = pcm);
        }
        "inject" => {
            // GAIN in percent, or with a trailing `m` in tenths of a percent (`5m` = 0.5 %)
            let gain = match w.next() {
                Some(g) if g.ends_with('m') => dec(Some(g.trim_end_matches('m'))).unwrap_or(1000),
                g => dec(g).unwrap_or(100) * 10,
            }
            .min(4000) as usize;
            let room = dec(w.next()).unwrap_or(100).min(100) as usize;
            // (a part of the recording: from and to, in milliseconds)
            let from = dec(w.next()).unwrap_or(0) as usize * 16;
            let to = dec(w.next()).map_or(usize::MAX, |ms| ms as usize * 16);
            let n = clip::BUF
                .lock(|b| b.borrow().0.len())
                .min(to)
                .saturating_sub(from);
            clip::GAIN.store(gain, Relaxed);
            clip::ROOM.store(room, Relaxed);
            clip::END.store(to, Relaxed);
            clip::AT.store(from, Relaxed);
            log::info!(
                "bringup: inject: {n} samples ({} ms) into the microphone from now, gain {}.{} %, the room at {room} %",
                n / 16,
                gain / 10,
                gain % 10
            );
        }
        // Waveshare: `duplex SECS [VOLUME] [USER_DBFS] [tone|rec|noise] [dump]`: the uploaded
        // clip (`clip`; none: 1 kHz) through the speaker for SECS while the microphone records through the
        // audio task's echo control; with USER_DBFS a sound of that level (RMS, e.g. 30 for
        // -30 dBFS) is added to the microphone from 3 s on (a user talking over the bot): a
        // voiced test sound for 2 s (`tone`), a recorded voice for 2.5 s (`rec`), or 300 ms of
        // broadband noise (`noise`). Then what a call does next with it (level control,
        // high-pass, the session's barge-in detector, fakegrok's server detector), how much
        // of the start of the sound reached the uplink, and with `dump` the microphone, the
        // reference and the uplink as `#D` lines
        #[cfg(board_audio = "codec")]
        "duplex" => {
            let secs = dec(w.next()).unwrap_or(8).clamp(1, 20);
            let vol = dec(w.next()).unwrap_or(100).min(100) as u8;
            let user = dec(w.next()).filter(|&d| d > 0);
            let (mut kind, mut dump) = (Sound::Tone, false);
            for word in w.by_ref() {
                match word {
                    "rec" => kind = Sound::Recorded,
                    "noise" => kind = Sound::Noise,
                    "dump" => dump = true,
                    _ => {}
                }
            }
            duplex(secs, vol, user.map(|db| (db, kind)), dump).await;
        }
        // Waveshare: `aecbench [BLOCKS] [psram]`: the echo canceller's cost per 8 ms block
        #[cfg(board_audio = "codec")]
        "aecbench" => {
            let n = dec(w.next()).unwrap_or(1000).clamp(10, 10_000);
            aecbench(n, w.next() == Some("psram"));
        }
        // Waveshare: `dac ATT`: the codec's DAC attenuation in half dB, from its next start
        #[cfg(board_audio = "codec")]
        "dac" => {
            use assemble::audio::DAC_ATT_HALF_DB;
            if let Some(att) = dec(w.next()) {
                DAC_ATT_HALF_DB.store(att.min(120) as u8, Relaxed);
            }
            log::info!("bringup: DAC -{} half dB", DAC_ATT_HALF_DB.load(Relaxed));
        }
        // Waveshare: `micgain PGA ADC [LOUD]`: the microphone's gains from the codec's next
        // start (LOUD: the digital gain for a loud source, the sound receiver's)
        #[cfg(all(
            board_codec = "es8311",
            not(any(board_adc = "es7210", board_adc = "es7243e"))
        ))]
        "micgain" => {
            use assemble::audio::{MIC_ADC_DB, MIC_ADC_LOUD_DB, MIC_PGA_DB};
            if let (Some(pga), Some(adc)) = (dec(w.next()), dec(w.next())) {
                MIC_PGA_DB.store(pga.min(30) as u8, Relaxed);
                MIC_ADC_DB.store(adc.min(42) as u8, Relaxed);
            }
            if let Some(loud) = dec(w.next()) {
                MIC_ADC_LOUD_DB.store(loud.min(42) as u8, Relaxed);
            }
            log::info!(
                "bringup: microphone PGA {} dB + ADC {} dB (a loud source: {} dB) from the codec's next start",
                MIC_PGA_DB.load(Relaxed),
                MIC_ADC_DB.load(Relaxed),
                MIC_ADC_LOUD_DB.load(Relaxed)
            );
        }
        "uplink" => {
            let off = w.next() == Some("off");
            callaudio::uplink::BYPASS.store(off, Relaxed);
            log::info!(
                "bringup: the conversations' level control is {}",
                if off { "OFF" } else { "on" }
            );
        }
        "wakebot" => {
            // (the rest of the line: a bot's name as the list shows it; empty: the main bot)
            let name = line.get(7..).unwrap_or("").trim();
            station::wake::BRINGUP_TARGET.lock(|n| *n.borrow_mut() = name.into());
            log::info!("bringup: \"Hey Grok\" goes to {name:?} from the next bots list on");
        }
        "vol" => {
            // (in RAM only: the stored setting is not touched, and a restart brings it back)
            let vol = dec(w.next()).unwrap_or(60).min(100) as u8;
            let old = SHARED.volume.swap(vol, Relaxed);
            log::info!(
                "bringup: volume {old} -> {vol} until the next restart or change in Settings"
            );
        }
        "hear" => {
            let (secs, stall) = (dec(w.next()).unwrap_or(5), dec(w.next()).unwrap_or(0));
            hear(secs, stall, w.next() == Some("up")).await
        }
        "vmem" => {
            // A call's playout memory (20 s at 24 kHz, PSRAM) as it was taken before hw-speed2
            // (zeroed) and as it is now (allocated only; written as the audio arrives)
            let n = 24_000 * 20;
            let t = Instant::now();
            let zeroed = alloc::vec![0i16; n];
            let z = t.elapsed().as_micros();
            drop(zeroed);
            let t = Instant::now();
            let lazy: Vec<i16> = Vec::with_capacity(n);
            let l = t.elapsed().as_micros();
            log::info!(
                "bringup: vmem: {} kB zeroed in {z} us, allocated in {l} us (at {:p})",
                n * 2 / 1000,
                lazy.as_ptr()
            );
            drop(lazy);
            // ... and a dictation's recording (20 s at 16 kHz), zeroed before followups,
            // allocated only now (written as the recording arrives)
            let n = 32_000 * 20;
            let t = Instant::now();
            let zeroed = alloc::vec![0u8; n];
            let z = t.elapsed().as_micros();
            drop(zeroed);
            let t = Instant::now();
            let lazy: Vec<u8> = Vec::with_capacity(n);
            let l = t.elapsed().as_micros();
            log::info!(
                "bringup: vmem: dictation {} kB zeroed in {z} us, allocated in {l} us (at {:p})",
                n / 1000,
                lazy.as_ptr()
            );
        }
        "dpop" => {
            // What a DPoP proof costs the PRO core's executor (the network's): the key's
            // derivation (a scalar multiplication; a proof did two of them before hw-speed2)
            // and the signature (one more). Run with `lag on` to see the executor's stall.
            let t = Instant::now();
            let key = grokclient::session::DpopKey::from_secret([0x5a; 32]).expect("a key");
            let derive = t.elapsed().as_millis();
            let t = Instant::now();
            let proof = key.proof("POST", "https://example.invalid/oauth/token", 1, "jti");
            let sign = t.elapsed().as_millis();
            log::info!(
                "bringup: dpop: key derived in {derive} ms, a proof signed in {sign} ms ({} B); a proof that derives the key twice: {} ms",
                proof.len(),
                2 * derive + sign
            );
        }
        "lag" => match w.next() {
            Some("on") => lag::EVERY_SECOND.store(true, Relaxed),
            Some("off") => lag::EVERY_SECOND.store(false, Relaxed),
            _ => log::warn!("bringup: lag on|off (one line a second while it is on)"),
        },
        "echo" => {
            let (hz, ms) = (dec(w.next()).unwrap_or(1000), dec(w.next()).unwrap_or(500));
            let rec = dec(w.next()).unwrap_or(300);
            let dump = dec(w.next()).unwrap_or(0) as usize;
            tone(hz, ms).await;
            mic(rec, dump).await;
        }
        "spk" => {
            let rate = dec(w.next()).unwrap_or(16000);
            let (hz, ms) = (dec(w.next()).unwrap_or(1000), dec(w.next()).unwrap_or(500));
            let step = 2.0 * core::f32::consts::PI * hz as f32 / rate as f32;
            let total = (ms.min(10_000) as u64 * rate as u64 / 1000) as usize;
            let pcm = (0..total).map(|i| (libm::sinf(step * i as f32) * 0.4 * 32767.0) as i16);
            play_iter(rate, pcm).await;
        }
        "sweep" => {
            let vol = dec(w.next()).unwrap_or(60).min(100) as u8;
            let (f0, f1) = (
                dec(w.next()).unwrap_or(500) as f32,
                dec(w.next()).unwrap_or(7000) as f32,
            );
            let ms = dec(w.next()).unwrap_or(2000).min(10_000);
            let total = (ms * 16) as usize;
            // logarithmic sweep, 0.5 of full scale
            let k = libm::logf(f1 / f0);
            let t_end = ms as f32 / 1000.0;
            let pcm = (0..total).map(move |i| {
                let t = i as f32 / 16000.0;
                let ph = 2.0 * core::f32::consts::PI * f0 * t_end / k
                    * (libm::expf(k * t / t_end) - 1.0);
                (libm::sinf(ph) * 0.5 * 32767.0) as i16
            });
            let old = SHARED.volume.swap(vol, Relaxed);
            play_iter(16000, pcm).await;
            SHARED.volume.store(old, Relaxed);
        }
        "sonicrx" => {
            let ssid = w.next().unwrap_or("bringup");
            let rng = esp_hal::rng::Rng::new();
            let mut secret = [0u8; 32];
            for c in secret.chunks_mut(4) {
                c.copy_from_slice(&rng.random().to_le_bytes());
            }
            static SEQ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0xB000);
            let id = SEQ.fetch_add(1, Relaxed);
            SHARED
                .audio_cmd
                .send(AudioCmd::SonicStart {
                    id,
                    secret,
                    ssid: ssid.into(),
                })
                .await;
            log::info!("bringup: sonicrx: session {id} for {ssid:?} (nothing will be joined)");
        }
        "sonicstop" => SHARED.audio_cmd.send(AudioCmd::Stop).await,
        // `wifisonic SSID`: what choosing a secured network on the WiFi list does (the app's
        // sound session, the QR page with its progress)
        "wifisonic" => {
            let ssid = w.next().unwrap_or("bringup").into();
            SHARED
                .actions
                .send(uimodel::Action::WifiPasswordBySound { ssid })
                .await;
        }
        // Waveshare: `sonicself VOLUME URL PASSWORD [SEED|rec]`: the page's sound for URL through
        // this board's own speaker (24 kHz) while its sound receiver listens (`wifisonic`,
        // `sonicrx`): the acoustic path of a phone held to the board
        #[cfg(board_audio = "codec")]
        "sonicself" => {
            let (Some(vol), Some(url), Some(pw)) = (dec(w.next()), w.next(), w.next()) else {
                log::warn!("bringup: sonicself VOLUME URL PASSWORD [SEED]");
                return true;
            };
            let rng = esp_hal::rng::Rng::new();
            let mut eph = [0u8; 32];
            for c in eph.chunks_mut(4) {
                c.copy_from_slice(&rng.random().to_le_bytes());
            }
            let rec = match w.next() {
                Some("rec") => true,
                seed => {
                    if let Some(seed) = hex(seed) {
                        eph = [seed as u8; 32];
                    }
                    false
                }
            };
            // (the page's default for the link: the chime for `?v=2`, the classic sound without it)
            let modem = link_modem(url);
            let m = match sonic::encode_for_url(url, pw.as_bytes(), eph)
                .ok()
                .and_then(|f| modem.modulator(f.as_bytes(), assemble::audio::I2S_RATE).ok())
            {
                Some(m) => m,
                None => {
                    log::warn!("bringup: sonicself: cannot encode");
                    return true;
                }
            };
            log::info!(
                "bringup: sonicself: {} samples at 24 kHz, volume {vol}",
                m.total_samples()
            );
            // (`rec`: what the receiver got meanwhile, as `#P` lines like `rec`'s)
            if rec && !station::audio::tap::arm(m.total_samples() * 2 / 3 + 16_000) {
                log::warn!("bringup: sonicself: no memory for the recording");
            }
            let n = assemble::audio::bringup_play(
                m.map(|f| (f * 32767.0) as i16),
                vol.min(100) as u8,
            )
            .await;
            log::info!("bringup: sonicself: {n} samples played");
            if rec {
                let pcm = station::audio::tap::take();
                log::info!("bringup: sonicself: {} samples recorded", pcm.len());
                dump_b64("#P", pcm.iter().flat_map(|s| s.to_le_bytes())).await;
            }
        }
        "sonictx" => {
            let (Some(vol), Some(rate), Some(url), Some(pw)) =
                (dec(w.next()), dec(w.next()), w.next(), w.next())
            else {
                log::warn!("bringup: sonictx VOLUME RATE URL PASSWORD");
                return true;
            };
            let rng = esp_hal::rng::Rng::new();
            let mut eph = [0u8; 32];
            for c in eph.chunks_mut(4) {
                c.copy_from_slice(&rng.random().to_le_bytes());
            }
            // (a fixed ephemeral secret makes the frame reproducible on the host:
            // `sonic_cli encode --seed`; for measurements only)
            if let Some(seed) = hex(w.next()) {
                eph = [seed as u8; 32];
            }
            let frame = match sonic::encode_for_url(url, pw.as_bytes(), eph) {
                Ok(f) => f,
                Err(e) => {
                    log::warn!("bringup: sonictx: {e}");
                    return true;
                }
            };
            let m = match link_modem(url).modulator(frame.as_bytes(), rate) {
                Ok(m) => m,
                Err(e) => {
                    log::warn!("bringup: sonictx: {e:?}");
                    return true;
                }
            };
            log::info!(
                "bringup: sonictx: frame of {} bytes, the {:?} sound, {} samples at {rate} Hz, volume {vol}",
                frame.as_bytes().len(),
                link_modem(url),
                m.total_samples()
            );
            let old = SHARED.volume.swap(vol.min(100) as u8, Relaxed);
            play_iter(rate, m.map(|f| (f * 32767.0) as i16)).await;
            SHARED.volume.store(old, Relaxed);
        }
        "i2c" => i2c(&mut w).await,
        "axp" => {
            let Some(c) = ctx() else { return true };
            let mut out = HexOut::new("#A");
            for base in (0u8..0xC0).step_by(16) {
                let mut b = [0u8; 16];
                if let Err(e) = c
                    .i2c
                    .lock()
                    .await
                    .write_read_async(0x34u8, &[base], &mut b)
                    .await
                {
                    log::warn!("bringup: axp {base:#04x}: {e:?}");
                    return true;
                }
                out.push(&b).await;
            }
            out.finish().await;
        }
        "reg" => {
            let Some(addr) = hex(w.next()) else {
                log::warn!("bringup: reg ADDR [N]");
                return true;
            };
            let n = dec(w.next()).unwrap_or(1).min(64);
            // (the chip's peripheral registers; on the P4 also its internal RAM: DMA descriptors)
            #[cfg(target_arch = "xtensa")]
            let ok = (0x3FF0_0000..0x3FF8_0000).contains(&addr);
            #[cfg(target_arch = "riscv32")]
            let ok = (0x5000_0000..0x5020_0000).contains(&addr)
                || (0x4FF0_0000..0x4FFC_0000).contains(&addr);
            if !ok || addr & 3 != 0 {
                log::warn!("bringup: reg: peripheral registers only");
                return true;
            }
            for i in 0..n {
                let a = addr + 4 * i;
                // SAFETY: an aligned read in the peripheral address range
                let v = unsafe { (a as *const u32).read_volatile() };
                esp_println::println!("#R {a:08x} {v:08x}");
            }
        }
        "regw" => {
            let (Some(addr), Some(v)) = (hex(w.next()), hex(w.next())) else {
                log::warn!("bringup: regw ADDR VALUE");
                return true;
            };
            if !(0x3FF0_0000..0x3FF8_0000).contains(&addr) || addr & 3 != 0 {
                return true;
            }
            unsafe { (addr as *mut u32).write_volatile(v) };
            esp_println::println!("#R {addr:08x} <- {v:08x}");
        }
        "cbench" => {
            let arg = w.next();
            let n = dec(arg).unwrap_or(16) as usize;
            if arg == Some("check") {
                super::cryptobench::check()
            } else if let Some(sub @ ("split" | "rx")) = w.next() {
                if sub == "split" {
                    super::cryptobench::split(n).await
                } else {
                    super::cryptobench::rx(n)
                }
            } else {
                super::cryptobench::run(n).await
            }
        }
        "memtag" => memtag(w.next() == Some("dump")).await,
        "psram" => {
            let (start, len) = (crate::mem::external_start(), crate::mem::external_total());
            log::info!(
                "bringup: psram heap {:#x}+{} KiB, free {} B",
                start,
                len / 1024,
                crate::mem::external_free(),
            );
        }
        "ptest" => {
            let kb = dec(w.next()).unwrap_or(256) as usize;
            let seed = Instant::now().as_ticks() as u32 | 1;
            // `ptest KB upper`: a block of the upper half (the APP CPU's cache)
            if w.next() == Some("upper") {
                let mut v = allocator_api2::vec::Vec::<u32, _>::new_in(crate::mem::AppHalf);
                if v.try_reserve_exact(kb * 256).is_err() {
                    log::warn!("bringup: ptest: no {kb} KiB block in the upper half");
                    return true;
                }
                pattern(v.as_mut_ptr() as usize, kb * 256, seed).await;
                return true;
            }
            let mut v: allocator_api2::vec::Vec<u32, esp_alloc::ExternalMemory> =
                allocator_api2::vec::Vec::new_in(esp_alloc::ExternalMemory);
            if v.try_reserve_exact(kb * 256).is_err() {
                log::warn!("bringup: ptest: no {kb} KiB block in PSRAM");
                return true;
            }
            let addr = v.as_mut_ptr() as usize;
            pattern(addr, kb * 256, seed).await;
        }
        "praw" => {
            let (Some(addr), Some(kb)) = (hex(w.next()), dec(w.next())) else {
                log::warn!("bringup: praw ADDR KB");
                return true;
            };
            if !(0x3F80_0000..0x3FC0_0000).contains(&addr)
                || addr as usize + kb as usize * 1024 > 0x3FC0_0000
            {
                log::warn!("bringup: praw: outside the PSRAM window");
                return true;
            }
            let seed = Instant::now().as_ticks() as u32 | 1;
            pattern(addr as usize, kb as usize * 256, seed).await;
        }
        "fstress" => {
            let rounds = dec(w.next()).unwrap_or(10);
            // options: `keys` presses C and A (the UI navigates and repaints: not on a
            // signed-in station), `load` keeps the APP core busy with PSRAM traffic
            let (mut keys, mut load, mut stall, mut upper) = (false, false, false, false);
            for opt in w {
                keys |= opt == "keys";
                load |= opt == "load";
                // `upper`: the load's block in the upper half of PSRAM (the APP CPU's cache)
                upper |= opt == "upper";
                // `stall`: stop the APP core the old way (RTC stall bits), for comparison
                stall |= opt == "stall";
            }
            crate::platform::flash::FORCE_STALL.store(stall, Relaxed);
            KEYS.store(keys, Relaxed);
            let block: Option<allocator_api2::vec::Vec<u32, esp_alloc::ExternalMemory>> =
                (load && !upper).then(|| {
                    let mut v = allocator_api2::vec::Vec::new_in(esp_alloc::ExternalMemory);
                    v.resize(16 * 1024, 0u32);
                    v
                });
            let block_up: Option<allocator_api2::vec::Vec<u32, crate::mem::AppHalf>> =
                (load && upper).then(|| {
                    let mut v = allocator_api2::vec::Vec::new_in(crate::mem::AppHalf);
                    v.resize(16 * 1024, 0u32);
                    v
                });
            let at = block
                .as_ref()
                .map(|b| b.as_ptr())
                .or(block_up.as_ref().map(|b| b.as_ptr()));
            if let Some(at) = at {
                LOAD_PASSES.store(0, Relaxed);
                LOAD_ADDR.store(at as u32, Relaxed);
            }
            fstress(rounds).await;
            crate::platform::flash::FORCE_STALL.store(false, Relaxed);
            LOAD_ADDR.store(0, Relaxed);
            // (the APP core finishes its pass before the block goes away)
            Timer::after(Duration::from_millis(300)).await;
            log::info!(
                "bringup: fstress: APP-core load passes {}",
                LOAD_PASSES.load(Relaxed)
            );
            drop(block);
            drop(block_up);
        }
        "rtc" => {
            let Some(c) = ctx() else { return true };
            let mut b = [0u8; 16];
            let r = c
                .i2c
                .lock()
                .await
                .write_read_async(0x51u8, &[0x00], &mut b)
                .await;
            log::info!(
                "bringup: rtc registers {b:02x?} ({r:?}); decoded unix {:?}",
                c.rtc.read().await
            );
        }
        "rtcset" => {
            let (Some(c), Some(unix)) = (ctx(), w.next().and_then(|s| s.parse::<u64>().ok()))
            else {
                return true;
            };
            c.rtc.write(unix).await;
            log::info!("bringup: rtc set to {unix}, reads {:?}", c.rtc.read().await);
        }
        "stack" => {
            let Some(c) = ctx() else { return true };
            let (lo, hi, lo1, hi1) = c.stacks;
            log::info!(
                "bringup: STACK main used {} of {} B, core 1 used {} of {} B; flushes {}, lost SPI completions {}",
                crate::stack::used(lo, hi, 64),
                hi - lo,
                crate::stack::used(lo1, hi1, 1024),
                hi1 - lo1,
                assemble::FLUSH_COUNT.load(Relaxed),
                assemble::LCD_LOST.load(Relaxed)
            );
        }
        "colors" => {
            let off = w.next() == Some("off");
            lcd::REQ.store(if off { 2 } else { 1 }, Relaxed);
            poke_ui().await;
        }
        "lcd" => {
            let mut n = 0;
            for (slot, tok) in lcd::CMD.iter().zip(&mut w) {
                let Some(v) = hex(Some(tok)) else { break };
                slot.store(v as u8, Relaxed);
                n += 1;
            }
            if n == 0 {
                log::warn!("bringup: lcd CMD [DATA..] (hex)");
                return true;
            }
            lcd::CMD_LEN.store(n, Relaxed);
            lcd::REQ.store(3, Relaxed);
            poke_ui().await;
        }
        _ => return false,
    }
    true
}

/// Make the UI task call the display driver: a touch in the status bar wakes it.
async fn poke_ui() {
    station::ui_task::BRINGUP_FLUSH.store(true, Relaxed);
    for phase in [TouchPhase::Down, TouchPhase::Up] {
        EVENTS
            .send((
                InputEvent::Touch {
                    phase,
                    x: 160,
                    y: 2,
                },
                Instant::now(),
            ))
            .await;
        Timer::after(Duration::from_millis(80)).await;
    }
    Timer::after(Duration::from_millis(200)).await;
    if lcd::REQ.load(Relaxed) != 0 {
        log::info!("bringup: the panel request waits for the UI task");
    }
}

/// Record what the sound receiver is fed for `secs` seconds (its screen must be open), with
/// its own numbers once a second in the log, then dump the samples as `#P` base64 lines.
async fn rec(secs: u32) {
    use station::audio::tap;
    let want = secs.clamp(1, 30) as usize * 16_000;
    if SHARED.audio_state.load(Relaxed) != station::AudioState::Sonic as u8 {
        log::warn!("bringup: rec: the sound receiver is not running (tap a secured network first)");
        return;
    }
    let (over0, t0) = (assemble::micdbg::OVERRUNS.load(Relaxed), Instant::now());
    assemble::micdbg::GAP_MAX_MS.store(0, Relaxed);
    if !tap::arm(want) {
        log::warn!("bringup: rec: no memory for {secs} s");
        return;
    }
    log::info!("bringup: rec: recording {secs} s of the receiver's input NOW");
    while tap::armed() && t0.elapsed() < Duration::from_secs(secs as u64 + 3) {
        Timer::after(Duration::from_millis(100)).await;
    }
    let pcm = tap::take();
    let (mut min, mut max, mut clip, mut sq) = (0i16, 0i16, 0u32, 0u64);
    for &s in pcm.iter() {
        min = min.min(s);
        max = max.max(s);
        clip += (s <= -32700 || s >= 32700) as u32;
        sq += (s as i64 * s as i64) as u64;
    }
    log::info!(
        "bringup: rec: {} samples in {} ms; min {min} max {max}, {clip} samples at full scale, rms {}; capture overruns during the recording {}, longest time between two reads of the microphone ring {} ms",
        pcm.len(),
        t0.elapsed().as_millis(),
        libm::sqrtf((sq / pcm.len().max(1) as u64) as f32) as i32,
        assemble::micdbg::OVERRUNS.load(Relaxed) - over0,
        assemble::micdbg::GAP_MAX_MS.load(Relaxed),
    );
    dump_b64("#P", pcm.iter().flat_map(|s| s.to_le_bytes())).await;
}

async fn shot() {
    let scr = CrossCoreScreen::new(assemble::W, assemble::H);
    scr.freeze();
    let mut out = HexOut::new("#S");
    let mut row = [0u16; assemble::W];
    let mut cur: Option<(u16, u8)> = None;
    for y in 0..assemble::H {
        scr.read(0, y as u16, &mut row);
        for &p in &row {
            cur = match cur {
                Some((c, n)) if c == p && n < 255 => Some((c, n + 1)),
                Some((c, n)) => {
                    out.push(&[n, (c >> 8) as u8, c as u8]).await;
                    Some((p, 1))
                }
                None => Some((p, 1)),
            };
        }
    }
    if let Some((c, n)) = cur {
        out.push(&[n, (c >> 8) as u8, c as u8]).await;
    }
    scr.thaw();
    out.finish().await;
}

async fn mic(ms: u32, dump: usize) {
    let sh = &SHARED;
    while sh.pcm_in.try_receive().is_ok() {}
    assemble::micdbg::reset();
    let want = (ms as usize) * 16;
    let mut keep: Vec<i16> = Vec::new();
    let _ = keep.try_reserve_exact(dump.min(want));
    let (mut n, mut min, mut max, mut sum, mut sq) = (0usize, i16::MAX, i16::MIN, 0i64, 0u64);
    let (mut or, mut and, mut zc, mut prev) = (0u16, 0xffffu16, 0u32, 0i16);
    let mut blocks = 0u32;
    sh.audio_cmd.send(AudioCmd::RecStart { rate: 16000 }).await;
    let t0 = Instant::now();
    let mut first: Option<Duration> = None;
    let mut how = "complete";
    while n < want {
        match with_timeout(Duration::from_millis(1000), sh.pcm_in.receive()).await {
            Ok(b) if b.len == 0 => {
                how = "the capture ended by itself (driver error: see the log above)";
                break;
            }
            Ok(b) => {
                first.get_or_insert(t0.elapsed());
                blocks += 1;
                for &s in &b.data[..b.len as usize] {
                    n += 1;
                    min = min.min(s);
                    max = max.max(s);
                    sum += s as i64;
                    sq += (s as i64 * s as i64) as u64;
                    or |= s as u16;
                    and &= s as u16;
                    if (s >= 0) != (prev >= 0) {
                        zc += 1;
                    }
                    prev = s;
                    if keep.len() < dump {
                        keep.push(s);
                    }
                }
            }
            Err(_) => {
                how = "no samples for a second";
                break;
            }
        }
    }
    let wall = t0.elapsed();
    sh.audio_cmd.send(AudioCmd::Stop).await;
    let nn = n.max(1) as i64;
    let mean = sum / nn;
    let var = (sq / nn as u64) as i64 - mean * mean;
    let rms = libm::sqrtf(var.max(0) as f32);
    log::info!(
        "bringup: mic: {how}: {n} samples in {} ms ({} blocks, first after {} ms), min {min} max {max} mean {mean} rms {} ({} dBFS), zero crossings {zc}, bits or {or:#06x} and {and:#06x}",
        wall.as_millis(),
        blocks,
        first.map_or(0, |d| d.as_millis()),
        rms as i32,
        (20.0 * libm::log10f((rms.max(1.0)) / 32768.0)) as i32,
    );
    let d = assemble::micdbg::get();
    log::info!(
        "bringup: mic raw (in front of the DC blocker): {} words in {} reads (largest {} bytes), min {} max {} mean {}, head {:02x?}",
        d.n,
        d.reads,
        d.read_max,
        d.min,
        d.max,
        if d.n > 0 { d.sum / d.n as i64 } else { 0 },
        d.head
    );
    if !keep.is_empty() {
        let mut out = HexOut::new("#M");
        for s in &keep {
            out.push(&s.to_le_bytes()).await;
        }
        out.finish().await;
    }
}

/// Whole screens one after another for `ms` while the microphone records.
async fn redraw(ms: u32) {
    let sh = &SHARED;
    while sh.pcm_in.try_receive().is_ok() {}
    sh.audio_cmd.send(AudioCmd::RecStart { rate: 16000 }).await;
    // (the codec's start is not what is measured)
    let started = with_timeout(Duration::from_secs(2), sh.pcm_in.receive()).await;
    let over0 = assemble::micdbg::OVERRUNS.load(Relaxed);
    let flushes0 = assemble::FLUSH_COUNT.load(Relaxed);
    assemble::micdbg::GAP_MAX_MS.store(0, Relaxed);
    let mut n = 0u32;
    let read = async {
        loop {
            n += sh.pcm_in.receive().await.len as u32;
        }
    };
    let draw = station::ui_task::bringup_redraw(sh);
    let both = embassy_futures::join::join(read, draw);
    let _ = with_timeout(Duration::from_millis(ms as u64), both).await;
    let gap = assemble::micdbg::GAP_MAX_MS.load(Relaxed);
    let restarts = assemble::micdbg::OVERRUNS.load(Relaxed) - over0;
    sh.audio_cmd.send(AudioCmd::Stop).await;
    log::info!(
        "bringup: redraw: {} screens in {ms} ms, microphone {} ({n} samples): the audio waited {gap} ms at most, {restarts} restarts",
        assemble::FLUSH_COUNT.load(Relaxed) - flushes0,
        if started.is_ok() { "on" } else { "silent" },
    );
}

/// Record the microphone for `secs` seconds through the audio task and dump it (`#P` lines:
/// `tools/hw/shot.py --rec`). `stall_ms`: once a second this reader keeps its core busy for
/// that long without a pause, as a TLS handshake does (150 ms at a time on the board): what a
/// dictation loses when the network core is not there to take the microphone's blocks.
///
/// `uplink`: what the conversations would get — the recording after the level control of
/// `callaudio::uplink` (its gain is in the log once a second).
async fn hear(secs: u32, stall_ms: u32, uplink: bool) {
    let mut level = uplink.then(|| callaudio::uplink::Uplink::new(16_000));
    let mut said = Instant::now();
    let sh = &SHARED;
    let want = secs.clamp(1, 30) as usize * 16_000;
    let mut pcm: Vec<i16> = Vec::new();
    if pcm.try_reserve_exact(want).is_err() {
        log::warn!("bringup: hear: no memory for {secs} s");
        return;
    }
    while sh.pcm_in.try_receive().is_ok() {}
    let over0 = assemble::micdbg::OVERRUNS.load(Relaxed);
    sh.audio_cmd.send(AudioCmd::RecStart { rate: 16000 }).await;
    let t0 = Instant::now();
    log::info!("bringup: hear: recording {secs} s NOW");
    let mut next_stall = Instant::now() + Duration::from_secs(1);
    while pcm.len() < want && t0.elapsed() < Duration::from_secs(secs as u64 + 2) {
        match with_timeout(Duration::from_millis(1000), sh.pcm_in.receive()).await {
            Ok(mut b) if b.len > 0 => {
                let n = b.len as usize;
                if let Some(level) = level.as_mut() {
                    level.process(&mut b.data[..n]);
                    if said.elapsed() >= Duration::from_secs(1) {
                        said = Instant::now();
                        log::info!("bringup: hear: uplink gain {} dB", level.gain_db() as i32);
                    }
                }
                let room = want - pcm.len();
                pcm.extend_from_slice(&b.data[..n.min(room)]);
            }
            _ => break,
        }
        if stall_ms > 0 && Instant::now() >= next_stall {
            let began = Instant::now();
            while began.elapsed() < Duration::from_millis(stall_ms as u64) {
                core::hint::spin_loop();
            }
            next_stall = Instant::now() + Duration::from_secs(1);
        }
    }
    let wall = t0.elapsed();
    sh.audio_cmd.send(AudioCmd::Stop).await;
    log::info!(
        "bringup: hear: {} samples in {} ms ({} ms of sound missing), capture overruns {}, the reader stalled {} ms once a second",
        pcm.len(),
        wall.as_millis(),
        (wall.as_millis() as i64 - pcm.len() as i64 / 16).max(0),
        assemble::micdbg::OVERRUNS.load(Relaxed) - over0,
        stall_ms
    );
    dump_b64("#P", pcm.iter().flat_map(|s| s.to_le_bytes())).await;
}

/// RMS and peak of a recording.
#[cfg(board_audio = "codec")]
fn level(pcm: &[i16]) -> (f32, i32) {
    let sq: f64 = pcm.iter().map(|&s| (s as f64) * (s as f64)).sum();
    let peak = pcm.iter().map(|&s| (s as i32).abs()).max().unwrap_or(0);
    (libm::sqrt(sq / pcm.len().max(1) as f64) as f32, peak)
}

#[cfg(board_audio = "codec")]
fn dbfs(rms: f32) -> f32 {
    20.0 * libm::log10f(rms.max(0.5) / 32768.0)
}

/// What a call does with the echo-controlled microphone (`MicLease` → the call → the session),
/// and fakegrok's model of the server's voice detector, over `out` (16 kHz): returns (times in
/// ms at which the session's barge-in detector found speech, the same for the server model,
/// the uplink after the level control).
#[cfg(board_audio = "codec")]
fn call_chain(out: &[i16]) -> (Vec<u32>, Vec<u32>, Vec<i16>) {
    use audiokit::{
        filter::DcBlocker,
        vad::{Vad, VadConfig, VadEvent},
    };
    let mut up = out.to_vec();
    let mut level = callaudio::uplink::Uplink::new(16_000);
    for b in up.chunks_mut(320) {
        level.process(b);
    }
    let mut hpf = DcBlocker::new(16_000, 80);
    hpf.process(&mut up);
    let (mut local, mut server) = (Vec::new(), Vec::new());
    let mut vad = Vad::new(16_000, VadConfig::barge_in());
    for (k, b) in up.chunks(160).enumerate() {
        if vad.process(b) == Some(VadEvent::SpeechStart) {
            local.push(k as u32 * 10);
        }
    }
    // fakegrok (tools/fakegrok/src/voice.rs `Vad`): mean |x| of 20 ms >= 600 for 60 ms
    let (mut run, mut speaking, mut quiet) = (0u32, false, 0u32);
    for (k, b) in up.chunks_exact(320).enumerate() {
        let mean = b.iter().map(|s| s.unsigned_abs() as u32).sum::<u32>() / 320;
        if mean >= 600 {
            run += 20;
            quiet = 0;
            if !speaking && run >= 60 {
                speaking = true;
                server.push(k as u32 * 20 + 20 - run);
            }
        } else {
            run = 0;
            quiet += 20;
            if speaking && quiet >= 300 {
                speaking = false;
            }
        }
    }
    (local, server, up)
}

#[cfg(board_audio = "codec")]
fn o_span_up(span: core::ops::Range<usize>, d: usize, n: usize) -> core::ops::Range<usize> {
    (span.start + d).min(n)..(span.end + d).min(n)
}

/// What `duplex` adds to the microphone.
#[cfg(board_audio = "codec")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sound {
    Tone,
    Recorded,
    Noise,
}

/// A person dictating (16 kHz), for `duplex ... rec`.
#[cfg(board_audio = "codec")]
static DICTATION: &[u8] = include_bytes!("../../../tools/grokctl/assets/dictation-16k.wav");

/// `duplex`: see the command.
#[cfg(board_audio = "codec")]
async fn duplex(secs: u32, vol: u8, user: Option<(u32, Sound)>, dump: bool) {
    use assemble::audio::tap;
    use callaudio::echo::pregate;
    let sh = &SHARED;
    let mut clip = clip::BUF.lock(|b| b.borrow().0.clone());
    if clip.is_empty() {
        // no clip uploaded (`clip`): a second of 1 kHz at -12 dBFS
        clip = (0..16_000)
            .map(|i| (libm::sinf(core::f32::consts::TAU * i as f32 / 16.0) * 8192.0) as i16)
            .collect();
    }
    if sh.audio_state.load(Relaxed) != station::AudioState::Idle as u8 {
        log::warn!("bringup: duplex: the audio task is busy");
        return;
    }
    // the user's sound, from 3 s on
    let kind = user.map(|(_, k)| k);
    let saved = user.map(|(db, kind)| {
        let rms = 32768.0 * libm::powf(10.0, -(db as f32) / 20.0);
        let sound: Vec<i16> = match kind {
            // 150 Hz and its harmonics to 3 kHz, 2 s (sum of the harmonics: RMS 0.893)
            Sound::Tone => (0..32_000)
                .map(|i| {
                    let t = i as f32 / 16_000.0;
                    let v: f32 = (1..=20)
                        .map(|h| {
                            libm::sinf(core::f32::consts::TAU * 150.0 * h as f32 * t)
                                / h as f32
                        })
                        .sum();
                    (v * rms / 0.893) as i16
                })
                .collect(),
            // the recording's first 2.5 s at `rms` while speaking (its 20 ms frames within
            // 20 dB of the loudest), from its first loud 10 ms on
            Sound::Recorded => {
                let mut i = 12;
                while &DICTATION[i..i + 4] != b"data" {
                    i += 8 + u32::from_le_bytes(DICTATION[i + 4..i + 8].try_into().unwrap())
                        as usize;
                }
                let x: Vec<f32> = DICTATION[i + 8..]
                    .chunks_exact(2)
                    .take(40_000)
                    .map(|c| f32::from(i16::from_le_bytes([c[0], c[1]])))
                    .collect();
                let frames: Vec<f32> = x.chunks(320).map(rms_f).collect();
                let peak = frames.iter().cloned().fold(0.0, f32::max);
                let act: Vec<f32> = frames.into_iter().filter(|&r| r > peak * 0.1).collect();
                let speech =
                    libm::sqrtf(act.iter().map(|r| r * r).sum::<f32>() / act.len() as f32);
                let g = rms / speech;
                let first = x
                    .chunks(160)
                    .position(|c| rms_f(c) * g > rms * 0.3)
                    .unwrap_or(0);
                x[first * 160..].iter().map(|s| (s * g) as i16).collect()
            }
            // 300 ms of uniform white noise
            Sound::Noise => {
                let amp = rms * 1.732;
                let mut seed = 891u32;
                (0..4800)
                    .map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        ((seed as f32 / u32::MAX as f32 * 2.0 - 1.0) * amp) as i16
                    })
                    .collect()
            }
        };
        clip::GAIN.store(1000, Relaxed);
        clip::ROOM.store(100, Relaxed);
        clip::END.store(usize::MAX, Relaxed);
        clip::ONSET.store(usize::MAX, Relaxed);
        clip::BUF.lock(|b| core::mem::replace(&mut b.borrow_mut().0, sound))
    });
    let play = secs as usize * 16_000;
    let total = play + 16_000;
    let mut out: Vec<i16> = Vec::new();
    // for every block of the uplink: how far the microphone was when it came (the look-ahead
    // may hold blocks back)
    let mut at: Vec<u32> = Vec::new();
    if out.try_reserve_exact(total).is_err()
        || at.try_reserve_exact(total / 128 + 8).is_err()
        || !tap::arm(total)
        || !pregate::arm(total)
    {
        log::warn!("bringup: duplex: no memory for {secs} s");
        let _ = (tap::take(), pregate::take());
        return;
    }
    while sh.pcm_in.try_receive().is_ok() {}
    let old = sh.volume.swap(vol, Relaxed);
    sh.audio_cmd.send(AudioCmd::RecStart { rate: 16_000 }).await;
    sh.audio_done.reset();
    sh.audio_cmd.send(AudioCmd::PlayStart { rate: 16_000 }).await;
    let t0 = Instant::now();
    log::info!(
        "bringup: duplex: {secs} s of the clip at volume {vol} while recording, NOW"
    );
    let feed = async {
        let mut samples = clip.iter().copied().cycle().take(play);
        loop {
            let mut b = station::PcmBlock {
                len: 0,
                data: [0; station::PcmBlock::CAP],
            };
            let mut n = 0;
            for (slot, s) in b.data.iter_mut().zip(&mut samples) {
                *slot = s;
                n += 1;
            }
            if n == 0 {
                break;
            }
            b.len = n as u8;
            if with_timeout(Duration::from_secs(2), sh.pcm_out.send(b)).await.is_err() {
                log::warn!("bringup: duplex: the speaker does not take samples");
                break;
            }
        }
        sh.audio_cmd.send(AudioCmd::PlayEnd).await;
        let _ = with_timeout(Duration::from_secs(5), sh.audio_done.wait()).await;
    };
    let mut armed = saved.is_some();
    let collect = async {
        while out.len() < total {
            match with_timeout(Duration::from_millis(1000), sh.pcm_in.receive()).await {
                Ok(b) if b.len > 0 => {
                    out.extend_from_slice(&b.data[..b.len as usize]);
                    at.push(pregate::len() as u32);
                }
                _ => break,
            }
            // (once: `mix` sets AT back to "off" at the end of the voice)
            if armed && out.len() >= 48_000 {
                armed = false;
                clip::AT.store(0, Relaxed);
            }
        }
    };
    embassy_futures::join::join(feed, collect).await;
    sh.audio_cmd.send(AudioCmd::RecStop).await;
    sh.volume.store(old, Relaxed);
    if let Some(clip_pcm) = saved {
        clip::AT.store(usize::MAX, Relaxed);
        clip::BUF.lock(|b| b.borrow_mut().0 = clip_pcm);
    }
    let pairs = tap::take();
    let pre = pregate::take();
    let n = (pairs.len() / 2).min(out.len()).min(pre.len());
    let mic: Vec<i16> = pairs.iter().step_by(2).copied().take(n).collect();
    let reference: Vec<i16> = pairs.iter().skip(1).step_by(2).copied().take(n).collect();
    // (the echo canceller delays its output by one block: 128 samples)
    let d = 128.min(n);
    let span = 16_000.min(n)..play.min(n).max(16_000.min(n));
    let (m, mp) = level(&mic[span.clone()]);
    let (r, rp) = level(&reference[span.clone()]);
    let o_span = (span.start + d).min(n)..(span.end + d).min(n);
    let (o, _) = level(&out[o_span]);
    let (q, _) = level(&out[(play + d + 4000).min(n)..n]);
    let clipped = mic.iter().filter(|&&s| s <= -32700 || s >= 32700).count();
    log::info!(
        "bringup: duplex: {n} samples in {} ms; from 1 s to the end of the clip: reference {:.1} dBFS (peak {rp}), microphone {:.1} dBFS (peak {mp}, {clipped} samples at full scale), uplink {:.1} dBFS: {:.1} dB less than the microphone; after the clip {:.1} dBFS",
        t0.elapsed().as_millis(),
        dbfs(r),
        dbfs(m),
        dbfs(o),
        dbfs(m) - dbfs(o),
        dbfs(q),
    );
    // the wall clock of a sample of the uplink (in samples of the microphone): when its block
    // came out of the audio task
    let wall = |i: usize| at.get(i / 128).map_or(i, |&a| a as usize);
    let held = at
        .iter()
        .enumerate()
        .map(|(k, &a)| (a as usize).saturating_sub((k + 1) * 128))
        .max()
        .unwrap_or(0);
    let (local, server, up) = call_chain(&out[..n]);
    let (suspects, confirmed) = barge_chain(&up, play.min(n));
    let (u, _) = level(&up[o_span_up(span.clone(), d, n)]);
    log::info!(
        "bringup: duplex: in a call: uplink after the level control {:.1} dBFS while the clip plays; the session's detector found speech at {:?} ms (suspected {:?}, confirmed {:?}), fakegrok's server model at {:?} ms; the look-ahead held a block {} ms at most",
        dbfs(u),
        local,
        suspects,
        confirmed,
        server,
        held / 16
    );
    let onset = clip::ONSET.load(Relaxed);
    if let (Some(kind), true) = (kind, onset < n) {
        // the start of the sound, as the canceller gave it to the gate and as it went out:
        // the share of the first 200 / 400 ms that went out as it was heard (comfort noise
        // does not correlate)
        let on = onset + d;
        let kept = |ms: usize| {
            let w = on..(on + ms * 16).min(n);
            let (mut po, mut pp) = (0f64, 0f64);
            for i in w {
                po += f64::from(pre[i]) * f64::from(out[i]);
                pp += f64::from(pre[i]) * f64::from(pre[i]);
            }
            (po / pp.max(1.0) * 100.0) as i32
        };
        let ms_after = |t: u32| -> Option<i64> {
            let i = t as usize * 16;
            (i + 1600 >= on).then(|| (wall(i) as i64 - on as i64) / 16)
        };
        let first_pass = (on / 128..n / 128).find(|&k| {
            let b = k * 128..k * 128 + 128;
            pre[b.clone()].iter().zip(&out[b]).all(|(p, o)| p == o)
        });
        log::info!(
            "bringup: duplex: the user's {} from {} ms: kept {} % of its first 200 ms, {} % of 400 ms; its first block went out {:?} ms after its start; the session suspected it after {:?} ms, confirmed (a cut) after {:?} ms; the server model after {:?} ms",
            match kind {
                Sound::Tone => "test voice",
                Sound::Recorded => "recorded voice",
                Sound::Noise => "noise burst",
            },
            on / 16,
            kept(200),
            kept(400),
            first_pass.map(|k| (wall(k * 128) as i64 - on as i64) / 16),
            suspects.iter().find_map(|&t| ms_after(t)),
            confirmed.iter().find_map(|&t| ms_after(t)),
            server.iter().find_map(|&t| ms_after(t)),
        );
    }
    if dump {
        dump_b64(
            "#D",
            (0..n).flat_map(|i| {
                let mut f = [0u8; 6];
                f[..2].copy_from_slice(&mic[i].to_le_bytes());
                f[2..4].copy_from_slice(&reference[i].to_le_bytes());
                f[4..].copy_from_slice(&out[i].to_le_bytes());
                f
            }),
        )
        .await;
    }
}

/// RMS of samples as floats.
#[cfg(board_audio = "codec")]
fn rms_f(x: &[f32]) -> f32 {
    libm::sqrtf(x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32)
}

/// The session's barge-in detector (`audiokit::barge`) over the call's uplink `up` (as
/// `call_chain` makes it), armed while the bot speaks (from 2 s to `bot` samples): when it
/// suspected and when it confirmed the caller (a cut), ms.
#[cfg(board_audio = "codec")]
fn barge_chain(up: &[i16], bot: usize) -> (Vec<u32>, Vec<u32>) {
    use audiokit::barge::{BargeEvent, BargeIn};
    let mut det = BargeIn::new(16_000);
    let (mut suspects, mut confirmed) = (Vec::new(), Vec::new());
    // (from 1.5 s on, armed from 2 s: the first second is the level control's start, before
    // anything plays, and a detector that hears it stays busy with it; in a call the bot has
    // spoken for a while when the caller talks over it)
    for (k, b) in up.chunks(160).enumerate().skip(150) {
        match det.process(b, (32_000..bot).contains(&(k * 160))) {
            Some(BargeEvent::Suspect) => suspects.push(k as u32 * 10 + 10),
            Some(BargeEvent::Confirmed { .. }) => confirmed.push(k as u32 * 10 + 10),
            _ => {}
        }
    }
    (suspects, confirmed)
}

/// `aecbench`: the canceller on a synthetic echo (noise through a short path), timed per block
/// with the CPU's cycle counter, on this core (the console's: PRO), storage in internal RAM or
/// PSRAM.
#[cfg(board_audio = "codec")]
fn aecbench(blocks: u32, psram: bool) {
    use audiokit::aec::{Aec, AecConfig, BLOCK};
    let cfg = AecConfig::default();
    let len = Aec::<alloc::boxed::Box<[f32]>>::storage_len(&cfg);
    let storage = if psram {
        alloc::vec![0.0f32; len].into_boxed_slice()
    } else {
        crate::mem::internal_f32s(len)
    };
    let internal = crate::mem::is_internal(storage.as_ptr());
    let mut aec = Aec::new(cfg, storage);
    let cycles = crate::chip::cycles;
    let mut seed = 0x1234_5678u32;
    let mut rnd = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 16) as i16 as i32
    };
    let mut hist = [0i32; 24];
    let (mut total, mut most, mut least) = (0u64, 0u32, u32::MAX);
    let (mut reference, mut mic, mut out) = ([0i16; BLOCK], [0i16; BLOCK], [0i16; BLOCK]);
    for _ in 0..blocks {
        for i in 0..BLOCK {
            hist.copy_within(0..23, 1);
            hist[0] = rnd() / 6;
            reference[i] = hist[0] as i16;
            mic[i] = ((hist[20] * 5 + hist[23] * 2) / 8 + rnd() / 400) as i16;
        }
        let c0 = cycles();
        aec.process(&mic, &reference, &mut out);
        let c = cycles().wrapping_sub(c0);
        total += c as u64;
        most = most.max(c);
        least = least.min(c);
    }
    let avg = (total / blocks as u64) as u32;
    // a block is 8 ms: 1.92 M cycles at 240 MHz
    let st = aec.stats();
    log::info!(
        "bringup: aecbench: {blocks} blocks, storage in {} ({} f32): {avg} cycles per block on average ({} us, {:.1} % of a core at 240 MHz), least {least}, most {most}; ERLE {:.1} dB, adapted {}",
        if internal { "internal RAM" } else { "PSRAM" },
        len,
        avg / 240,
        avg as f32 * 100.0 / 1_920_000.0,
        st.erle_db,
        st.adapted
    );
}

/// The ESP32's I2S1 clock divider register (the speaker's); 0 on the other chips.
fn i2s1_clkm() -> u32 {
    #[cfg(board_soc = "esp32")]
    return unsafe { (0x3FF6_D0AC as *const u32).read_volatile() };
    #[cfg(not(board_soc = "esp32"))]
    0
}

async fn tone(hz: u32, ms: u32) {
    let sh = &SHARED;
    sh.audio_done.reset();
    let t0 = Instant::now();
    sh.audio_cmd.send(AudioCmd::Tone { hz, ms }).await;
    // the amplifier's enable line while the tone plays
    Timer::after(Duration::from_millis((ms / 2) as u64)).await;
    let mut en = [0u8];
    if let Some(c) = ctx() {
        let _ = c
            .i2c
            .lock()
            .await
            .write_read_async(0x34u8, &[0x94], &mut en)
            .await;
    }
    let ok = with_timeout(
        Duration::from_millis(ms as u64 + 3000),
        sh.audio_done.wait(),
    )
    .await;
    log::info!(
        "bringup: tone {hz} Hz {ms} ms: {ok:?} after {} ms; AXP192 GPIO state while playing {:#04x} (bit 2 = SPK_EN), I2S1 clkm {:#010x}",
        t0.elapsed().as_millis(),
        en[0],
        i2s1_clkm(),
    );
}

/// Samples through `PlayStart` (the path of a call) at any rate the speaker offers.
pub(crate) async fn play_iter(rate: u32, mut pcm: impl Iterator<Item = i16>) {
    let sh = &SHARED;
    sh.audio_done.reset();
    let t0 = Instant::now();
    sh.audio_cmd.send(AudioCmd::PlayStart { rate }).await;
    let mut i = 0usize;
    'feed: loop {
        let mut b = station::PcmBlock {
            len: 0,
            data: [0; station::PcmBlock::CAP],
        };
        let mut n = 0;
        for (slot, s) in b.data.iter_mut().zip(&mut pcm) {
            *slot = s;
            n += 1;
        }
        if n == 0 {
            break;
        }
        b.len = n as u8;
        if with_timeout(Duration::from_secs(2), sh.pcm_out.send(b))
            .await
            .is_err()
        {
            log::warn!("bringup: play: the audio task does not take samples");
            break 'feed;
        }
        i += n;
    }
    let fed = t0.elapsed();
    sh.audio_cmd.send(AudioCmd::PlayEnd).await;
    let ok = with_timeout(Duration::from_secs(5), sh.audio_done.wait()).await;
    log::info!(
        "bringup: play at {rate} Hz: {i} samples fed in {} ms, played out {ok:?} after {} ms; I2S1 clkm {:#010x}",
        fed.as_millis(),
        t0.elapsed().as_millis(),
        i2s1_clkm(),
    );
}

async fn i2c(w: &mut core::str::SplitAsciiWhitespace<'_>) {
    let Some(c) = ctx() else { return };
    match w.next() {
        Some("scan") => {
            let mut found = heapless::String::<128>::new();
            for addr in 0x08u8..0x78 {
                let mut b = [0u8];
                if c.i2c.lock().await.read_async(addr, &mut b).await.is_ok() {
                    let _ = write!(found, " {addr:#04x}");
                }
            }
            log::info!("bringup: i2c devices:{found}");
        }
        Some("r") => {
            let (Some(addr), Some(reg)) = (hex(w.next()), hex(w.next())) else {
                return;
            };
            let n = dec(w.next()).unwrap_or(1).min(32) as usize;
            let mut b = [0u8; 32];
            let r = c
                .i2c
                .lock()
                .await
                .write_read_async(addr as u8, &[reg as u8], &mut b[..n])
                .await;
            log::info!(
                "bringup: i2c {addr:#04x} reg {reg:#04x}: {:02x?} ({r:?})",
                &b[..n]
            );
        }
        Some("w") => {
            let (Some(addr), Some(reg)) = (hex(w.next()), hex(w.next())) else {
                return;
            };
            let mut b = [0u8; 9];
            b[0] = reg as u8;
            let mut n = 1;
            for tok in w {
                let Some(v) = hex(Some(tok)) else { break };
                if n < b.len() {
                    b[n] = v as u8;
                    n += 1;
                }
            }
            let r = c.i2c.lock().await.write_async(addr as u8, &b[..n]).await;
            log::info!("bringup: i2c {addr:#04x} write {:02x?}: {r:?}", &b[..n]);
        }
        _ => log::warn!("bringup: i2c scan | r ADDR REG N | w ADDR REG BYTE.."),
    }
}

/// Flash stress on the unused OTA slot, the way the filesystem writes (4 KiB erase, 4 KiB
/// program, each its own parked critical section), while the UI repaints and a PSRAM block is
/// checked from both cores every round.
async fn fstress(rounds: u32) {
    const SPAN: u32 = 64 * 1024;
    const SECTOR: u32 = 4096;
    let mut flash = SafeFlash::new(unsafe { esp_hal::peripherals::FLASH::steal() });
    let Some((base, len)) = flash.partition("ota_1") else {
        log::warn!("bringup: fstress: no ota_1 partition");
        return;
    };
    let mut wbuf: allocator_api2::vec::Vec<u32, esp_alloc::InternalMemory> =
        allocator_api2::vec::Vec::new_in(esp_alloc::InternalMemory);
    let mut rbuf: allocator_api2::vec::Vec<u32, esp_alloc::InternalMemory> =
        allocator_api2::vec::Vec::new_in(esp_alloc::InternalMemory);
    wbuf.resize(SECTOR as usize / 4, 0);
    rbuf.resize(SECTOR as usize / 4, 0);
    const PS_WORDS: usize = 256 * 1024 / 4;
    let mut ps: allocator_api2::vec::Vec<u32, esp_alloc::ExternalMemory> =
        allocator_api2::vec::Vec::new_in(esp_alloc::ExternalMemory);
    if ps.try_reserve_exact(PS_WORDS).is_err() {
        log::warn!("bringup: fstress: no PSRAM block");
        return;
    }
    let ps_addr = ps.as_mut_ptr() as usize;
    let mut seed = Instant::now().as_ticks() as u32 | 1;
    do_job(Job {
        addr: ps_addr,
        words: PS_WORDS,
        check: 0,
        fill: seed,
    });
    fn bytes(v: &mut allocator_api2::vec::Vec<u32, esp_alloc::InternalMemory>) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(v.as_mut_ptr().cast::<u8>(), v.len() * 4) }
    }
    let flushes0 = assemble::FLUSH_COUNT.load(Relaxed);
    let t0 = Instant::now();
    let (mut erase_max, mut write_max, mut erase_sum, mut write_sum) = (0u64, 0u64, 0u64, 0u64);
    let (mut flash_bad, mut ps_bad, mut ops) = (0u32, 0u32, 0u32);
    for r in 0..rounds {
        let at = base + (r * SPAN) % (len - SPAN);
        for s in 0..SPAN / SECTOR {
            // something for the UI to repaint while the flash is busy: the keys under the screen
            if s % 4 == 0 && KEYS.load(Relaxed) {
                let key = if (r + s / 4) % 2 == 0 { Key::C } else { Key::A };
                let _ = EVENTS.try_send((InputEvent::Key { key, down: true }, Instant::now()));
                let _ = EVENTS.try_send((InputEvent::Key { key, down: false }, Instant::now()));
            }
            let a = at + s * SECTOR;
            if esp_hal::system::Cpu::current() != esp_hal::system::Cpu::ProCpu {
                esp_println::println!("#F this task runs on the APP CPU (sector {ops})");
            }
            let t = Instant::now();
            if let Err(e) = flash.erase(a, a + SECTOR) {
                log::warn!("bringup: fstress: erase {a:#x}: {e:?}");
                return;
            }
            let dt = t.elapsed().as_micros();
            erase_max = erase_max.max(dt);
            erase_sum += dt;
            for (i, wd) in wbuf.iter_mut().enumerate() {
                *wd = pat(seed ^ a, i);
            }
            let t = Instant::now();
            if let Err(e) = flash.write(a, bytes(&mut wbuf)) {
                log::warn!("bringup: fstress: write {a:#x}: {e:?}");
                return;
            }
            let dt = t.elapsed().as_micros();
            write_max = write_max.max(dt);
            write_sum += dt;
            ops += 1;
            embassy_futures::yield_now().await;
        }
        // read the span back
        for s in 0..SPAN / SECTOR {
            let a = at + s * SECTOR;
            if flash.read(a, bytes(&mut rbuf)).is_err() {
                flash_bad += 1024;
                continue;
            }
            for (i, wd) in rbuf.iter().enumerate() {
                if *wd != pat(seed ^ a, i) {
                    flash_bad += 1;
                }
            }
        }
        // the PSRAM block must have survived, seen from either core; then it is rewritten by
        // the core that did not write it last
        let next = seed.wrapping_add(2);
        let (b0, f0) = do_job(Job {
            addr: ps_addr,
            words: PS_WORDS,
            check: seed,
            fill: 0,
        });
        let (b1, f1) = if r % 2 == 0 {
            on_core1(Job {
                addr: ps_addr,
                words: PS_WORDS,
                check: seed,
                fill: next,
            })
            .await
        } else {
            let x = on_core1(Job {
                addr: ps_addr,
                words: PS_WORDS,
                check: seed,
                fill: 0,
            })
            .await;
            do_job(Job {
                addr: ps_addr,
                words: PS_WORDS,
                check: 0,
                fill: next,
            });
            x
        };
        if b0 != 0 || b1 != 0 {
            log::warn!(
                "bringup: fstress: PSRAM bad words: core0 {b0} (first {f0:#x}), core1 {b1} (first {f1:#x})"
            );
            ps_bad += b0 + b1;
        }
        seed = next;
        if r % 10 == 9 || r + 1 == rounds {
            log::info!(
                "bringup: fstress round {}/{}: {} sectors, flash bad words {}, psram bad words {}, erase avg {} max {} us, program avg {} max {} us, UI flushes {}, {} s",
                r + 1,
                rounds,
                ops,
                flash_bad,
                ps_bad,
                erase_sum / ops.max(1) as u64,
                erase_max,
                write_sum / ops.max(1) as u64,
                write_max,
                assemble::FLUSH_COUNT.load(Relaxed) - flushes0,
                t0.elapsed().as_secs()
            );
        }
    }
    drop(ps);
}

async fn memtag(dump: bool) {
    let v = crate::mem::tag::snapshot();
    let me = v.as_ptr() as u32;
    let ext = crate::mem::external_start() as u32;
    let half = ext + 2 * 1024 * 1024;
    // bytes and blocks by (core, region): internal, lower half, upper half
    let mut sum = [[(0u32, 0u32); 3]; 2];
    for e in v.iter().filter(|e| e.ptr != me) {
        let region = if !(ext..ext + 4 * 1024 * 1024).contains(&e.ptr) {
            0
        } else if e.ptr < half {
            1
        } else {
            2
        };
        let s = &mut sum[(e.size >> 31) as usize][region];
        s.0 += e.size & 0x7fff_ffff;
        s.1 += 1;
    }
    for (core, r) in sum.iter().enumerate() {
        log::info!(
            "memtag: core {core}: internal {} B in {} blocks, PSRAM lower {} B in {}, upper {} B in {}",
            r[0].0,
            r[0].1,
            r[1].0,
            r[1].1,
            r[2].0,
            r[2].1
        );
    }
    let (wi, we) = crate::mem::watermarks();
    esp_println::println!(
        "#T head blocks={} lost={} snapshot={me:08x} internal_free={} psram_free={} upper_free={} internal_min={wi} psram_min={we} t={}",
        v.len(),
        crate::mem::tag::LOST.load(Relaxed),
        crate::mem::internal_free(),
        crate::mem::external_free(),
        crate::mem::app_half_free(),
        Instant::now().as_millis()
    );
    if !dump {
        return;
    }
    for (i, e) in v.iter().enumerate() {
        if e.ptr == me {
            continue;
        }
        let mut line = heapless::String::<160>::new();
        let _ = write!(
            line,
            "#T {:08x} {} {}",
            e.ptr,
            e.size & 0x7fff_ffff,
            e.size >> 31
        );
        for pc in e.pc.iter().take_while(|&&p| p != 0) {
            let _ = write!(line, " {pc:08x}");
        }
        esp_println::println!("{line}");
        if i % 16 == 15 {
            Timer::after_millis(1).await;
        }
    }
    esp_println::println!("#T end");
}
