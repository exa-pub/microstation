//! Memory placement (ARCHITECTURE §5a): internal SRAM is the exception, PSRAM the default for
//! anything big. Lifted from the platform spike.
//!
//! * `Router` is the `#[global_allocator]`: requests below `SMALL_LIMIT` bytes go to the internal
//!   regions first, larger ones to PSRAM first; each falls back to the other kind.
//! * The C allocator symbols (`malloc`, `calloc`, `free`, ... and the `*_internal` variants that
//!   esp-radio needs) are provided here instead of by esp-alloc's `compat` feature, so plain
//!   `malloc`/`calloc` (MbedTLS, wpa_supplicant) follow a switchable policy, and the `*_internal`
//!   ones (everything the WiFi driver allocates) always stay in SRAM.
//! * `esp_alloc::InternalMemory` / `esp_alloc::ExternalMemory` are the explicit handles
//!   (`allocator_api2::vec::Vec::new_in(ExternalMemory)`); `ExternalMemory` is the lower half.
//! * PSRAM is two heaps, one per half of the 4 MiB window. In the `LowHigh` address mode
//!   (`board`) the lower 2 MiB go through the PRO CPU's cache — the cache that also holds the
//!   network core's code — and the upper 2 MiB through the APP CPU's, for both cores alike
//!   (each address has one cache: coherent). Large blocks go to the half of the core that asks:
//!   the UI's framebuffer, the audio task's buffers and whatever else the APP core allocates
//!   stay out of the network core's cache. Either half is the other's fallback.
use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicIsize, AtomicU8, AtomicUsize, Ordering::Relaxed};

use esp_alloc::{EspHeap, HEAP, HeapRegion, MemoryCapability};
use esp_hal::system::Cpu;

/// The upper half of the PSRAM window (APP CPU's cache). Empty until [`open_app_half`].
static APP_HEAP: EspHeap = EspHeap::empty();
static APP_START: AtomicUsize = AtomicUsize::new(0);
static APP_LEN: AtomicUsize = AtomicUsize::new(0);
/// 0 until the APP core has added the upper half (allocations then never fall in it).
static APP_END: AtomicUsize = AtomicUsize::new(0);

/// The part of the PSRAM window that goes through the APP CPU's cache, for [`open_app_half`].
#[cfg_attr(not(feature = "chip-esp32"), allow(dead_code))] // (the ESP32's two PSRAM halves)
pub fn set_app_half(start: usize, len: usize) {
    APP_START.store(start, Relaxed);
    APP_LEN.store(len, Relaxed);
}

/// On the APP core, before its tasks run (its cache is on from here): check the upper half of
/// the window with a sparse pattern from this core and make it the second PSRAM heap. Nothing
/// may be written there earlier: esp-hal starts the APP core with a flush of its cache that
/// drops dirty lines. Returns the bytes added.
pub fn open_app_half() -> usize {
    let (start, len) = (APP_START.load(Relaxed), APP_LEN.load(Relaxed));
    if len == 0 || Cpu::current() != Cpu::AppCpu {
        return 0;
    }
    // one word per KiB, each its own value, written, then read back
    let word = |i: usize| (start + i * 1024 + 1020) as *mut u32;
    let val = |i: usize| (i as u32).wrapping_mul(0x9E37_79B9) ^ 0xA5A5_5A5A;
    for i in 0..len / 1024 {
        unsafe { word(i).write_volatile(val(i)) };
    }
    let bad = (0..len / 1024)
        .filter(|&i| unsafe { word(i).read_volatile() } != val(i))
        .count();
    if bad > 0 {
        log::warn!(
            "mem: upper half of PSRAM: {bad} of {} KiB wrong: not used",
            len / 1024
        );
        return 0;
    }
    // SAFETY: the upper half is mapped, given to no other heap, and used from here on only
    unsafe {
        APP_HEAP.add_region(HeapRegion::new(
            start as *mut u8,
            len,
            MemoryCapability::External.into(),
        ));
    }
    APP_END.store(start + len, Relaxed);
    reset_watermarks();
    len
}

#[inline]
fn in_app_half(p: *mut u8) -> bool {
    (APP_START.load(Relaxed)..APP_END.load(Relaxed)).contains(&(p as usize))
}

/// Free bytes of the upper half (the APP core's).
pub fn app_half_free() -> usize {
    APP_HEAP.free()
}

/// The upper half as an explicit allocator (benchmarks).
#[cfg(feature = "bringup")]
#[derive(Clone, Copy)]
pub struct AppHalf;

#[cfg(feature = "bringup")]
unsafe impl allocator_api2::alloc::Allocator for AppHalf {
    fn allocate(
        &self,
        layout: Layout,
    ) -> Result<core::ptr::NonNull<[u8]>, allocator_api2::alloc::AllocError> {
        let p = unsafe { APP_HEAP.alloc_caps(MemoryCapability::External.into(), layout) };
        core::ptr::NonNull::new(p)
            .map(|p| core::ptr::NonNull::slice_from_raw_parts(p, layout.size()))
            .ok_or(allocator_api2::alloc::AllocError)
    }
    unsafe fn deallocate(&self, ptr: core::ptr::NonNull<u8>, layout: Layout) {
        unsafe { GlobalAlloc::dealloc(&APP_HEAP, ptr.as_ptr(), layout) }
    }
}

/// Address range the external RAM is mapped at (ESP32: 4 MB window; ESP32-S3: set by `init`).
static EXT_START: AtomicUsize = AtomicUsize::new(0x3F80_0000);
static EXT_END: AtomicUsize = AtomicUsize::new(0x3FC0_0000);

/// Tell the allocator where PSRAM is mapped (from `Psram::raw_parts`).
pub fn set_external_range(start: usize, len: usize) {
    EXT_START.store(start, Relaxed);
    EXT_END.store(start + len, Relaxed);
    // (the station checks that nothing with reference counts in there crosses the cores)
    station::crosscore::set_external_ram(start, len);
}

/// Where the external RAM starts.
#[cfg(feature = "bringup")]
pub fn external_start() -> usize {
    EXT_START.load(Relaxed)
}

/// Bytes of external RAM mapped.
pub fn external_total() -> usize {
    EXT_END.load(Relaxed) - EXT_START.load(Relaxed)
}

/// While set, Rust allocations made on the PRO core come from internal RAM whatever their size
/// (see [`internal_copy`]).
static PRO_FORCE_INTERNAL: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Clone `value` with every allocation of the clone in internal RAM, and drop the original.
///
/// This is the hand-over of ARCHITECTURE §5 / §5a rule 5 for messages that go from the PRO
/// core to the UI task on the APP core: whatever the sender allocated (PSRAM for anything of
/// 256 bytes or more) stays on its own core; the other core only ever sees the internal copy.
/// PRO core only, and only from task context (it is not re-entrant).
pub fn internal_copy<T: Clone>(value: T) -> T {
    PRO_FORCE_INTERNAL.store(true, Relaxed);
    let copy = value.clone();
    PRO_FORCE_INTERNAL.store(false, Relaxed);
    copy
}

/// `value` in a box in internal RAM whatever its size (PSRAM only if internal RAM is exhausted:
/// see [`is_internal`]). For what is shared lock-free between the cores, or read per byte on
/// the receive path (ARCHITECTURE §5a).
pub fn internal_box<T>(value: T) -> alloc::boxed::Box<T> {
    let layout = Layout::new::<T>();
    // SAFETY: a layout of a sized type; the block is written before the box owns it, and the
    // global allocator frees it wherever it came from (`dealloc_any`)
    unsafe {
        let p = alloc_pref(layout, false) as *mut T;
        if p.is_null() {
            alloc::alloc::handle_alloc_error(layout);
        }
        p.write(value);
        alloc::boxed::Box::from_raw(p)
    }
}

/// `len` zeroed `f32`s in internal RAM (PSRAM only if internal RAM is exhausted): the echo
/// canceller's storage (`callaudio::echo::set_storage`), read several times per 8 ms block.
pub fn internal_f32s(len: usize) -> alloc::boxed::Box<[f32]> {
    let layout = Layout::array::<f32>(len.max(1)).unwrap_or(Layout::new::<f32>());
    // SAFETY: the block is zeroed (a valid `f32` array) before the box owns it, and the global
    // allocator frees it wherever it came from (`dealloc_any`)
    unsafe {
        let p = alloc_pref(layout, false) as *mut f32;
        if p.is_null() {
            alloc::alloc::handle_alloc_error(layout);
        }
        p.write_bytes(0, len);
        alloc::boxed::Box::from_raw(core::ptr::slice_from_raw_parts_mut(p, len))
    }
}

/// `value` in a box in PSRAM whatever its size (internal RAM only if PSRAM is exhausted).
pub fn external_box<T>(value: T) -> alloc::boxed::Box<T> {
    let layout = Layout::new::<T>();
    // SAFETY: as `internal_box`
    unsafe {
        let p = alloc_pref(layout, true) as *mut T;
        if p.is_null() {
            alloc::alloc::handle_alloc_error(layout);
        }
        p.write(value);
        alloc::boxed::Box::from_raw(p)
    }
}

/// `p` is in internal RAM.
pub fn is_internal<T: ?Sized>(p: *const T) -> bool {
    !is_external(p as *const u8 as *mut u8)
}

/// Rust allocations of at least this many bytes prefer PSRAM.
pub const SMALL_LIMIT: usize = 256;

/// Where plain C `malloc`/`calloc`/`realloc` put their blocks.
#[allow(dead_code)] // the other policies are for experiments (see the spike's S10b)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum CPolicy {
    /// below `SMALL_LIMIT` internal, otherwise PSRAM
    BySize = 0,
    /// internal first (what esp-alloc's own shim does when internal regions are registered first)
    Internal = 1,
    /// PSRAM first, whatever the size
    External = 2,
}
static C_POLICY: AtomicU8 = AtomicU8::new(CPolicy::BySize as u8);
#[allow(dead_code)]
pub fn set_c_policy(p: CPolicy) {
    C_POLICY.store(p as u8, Relaxed);
}

static MIN_FREE_INTERNAL: AtomicUsize = AtomicUsize::new(usize::MAX);
static MIN_FREE_EXTERNAL: AtomicUsize = AtomicUsize::new(usize::MAX);
static TRACK: AtomicU8 = AtomicU8::new(1);
/// Bytes this allocator has handed out and not had back, internal and PSRAM (C and Rust
/// blocks, by their requested size; blocks from before a reset count when they go, so the
/// value is relative).
static OUT_INTERNAL: AtomicIsize = AtomicIsize::new(0);
static OUT_EXTERNAL: AtomicIsize = AtomicIsize::new(0);
/// The value of `OUT_*` when the heap was last read for the low-water mark.
static PEAK_INTERNAL: AtomicIsize = AtomicIsize::new(0);
static PEAK_EXTERNAL: AtomicIsize = AtomicIsize::new(0);
/// The heap is read again when the bytes out have grown this much past the last reading.
const PEAK_STEP: isize = 256;

pub fn internal_free() -> usize {
    HEAP.free_caps(MemoryCapability::Internal.into())
}
pub fn external_free() -> usize {
    HEAP.free_caps(MemoryCapability::External.into()) + APP_HEAP.free()
}
/// Lowest free internal / PSRAM heap seen since the last `reset_watermarks`.
pub fn watermarks() -> (usize, usize) {
    (
        MIN_FREE_INTERNAL.load(Relaxed),
        MIN_FREE_EXTERNAL.load(Relaxed),
    )
}
pub fn reset_watermarks() {
    MIN_FREE_INTERNAL.store(internal_free(), Relaxed);
    MIN_FREE_EXTERNAL.store(external_free(), Relaxed);
    PEAK_INTERNAL.store(OUT_INTERNAL.load(Relaxed), Relaxed);
    PEAK_EXTERNAL.store(OUT_EXTERNAL.load(Relaxed), Relaxed);
}
/// Low-water tracking off: no counting at all (for the `allocbench` comparison).
#[allow(dead_code)]
pub fn track(on: bool) {
    TRACK.store(on as u8, Relaxed);
}

/// A block of `size` bytes was handed out. The low-water mark: reading a heap's free bytes
/// takes its lock (and the PSRAM's two heaps' both), which cost every allocation ~6 µs —
/// ~40 ms of a TLS handshake's 6,700 (`allocbench`). The
/// free bytes are lowest when the most is handed out, so the heap is read only when the bytes
/// out reach a new high (by [`PEAK_STEP`]) since the last reading; between, an allocation
/// costs a counter. The mark can be up to `PEAK_STEP` bytes too high, and misses what other
/// users of the heaps (esp-rtos's stacks, the radio's `esp_alloc::InternalMemory`) took
/// without a new high of ours; [`info`] and [`report`] also count the free bytes of the moment.
#[inline]
fn note(external: bool, size: usize) {
    if TRACK.load(Relaxed) == 0 {
        return;
    }
    let (out, peak) = if external {
        (&OUT_EXTERNAL, &PEAK_EXTERNAL)
    } else {
        (&OUT_INTERNAL, &PEAK_INTERNAL)
    };
    let now = out.fetch_add(size as isize, Relaxed) + size as isize;
    if now >= peak.load(Relaxed) + PEAK_STEP {
        peak.fetch_max(now, Relaxed);
        if external {
            MIN_FREE_EXTERNAL.fetch_min(external_free(), Relaxed);
        } else {
            MIN_FREE_INTERNAL.fetch_min(internal_free(), Relaxed);
        }
    }
}

/// A block of `size` bytes came back.
#[inline]
fn unnote(external: bool, size: usize) {
    if TRACK.load(Relaxed) == 0 {
        return;
    }
    let out = if external {
        &OUT_EXTERNAL
    } else {
        &OUT_INTERNAL
    };
    out.fetch_sub(size as isize, Relaxed);
}

#[inline]
fn is_external(p: *mut u8) -> bool {
    (EXT_START.load(Relaxed)..EXT_END.load(Relaxed)).contains(&(p as usize))
}

#[derive(Clone, Copy)]
enum Src {
    Internal,
    /// the lower half of PSRAM
    Pro,
    /// the upper half
    App,
}

unsafe fn alloc_from(from: Src, layout: Layout) -> *mut u8 {
    unsafe {
        match from {
            Src::Internal => HEAP.alloc_caps(MemoryCapability::Internal.into(), layout),
            Src::Pro => HEAP.alloc_caps(MemoryCapability::External.into(), layout),
            Src::App => APP_HEAP.alloc_caps(MemoryCapability::External.into(), layout),
        }
    }
}

unsafe fn alloc_pref(layout: Layout, external_first: bool) -> *mut u8 {
    use Src::*;
    // PSRAM: the half whose cache belongs to the core that asks, then the other
    let app = Cpu::current() == Cpu::AppCpu;
    let order = match (external_first, app) {
        (true, false) => [Pro, App, Internal],
        (true, true) => [App, Pro, Internal],
        (false, false) => [Internal, Pro, App],
        (false, true) => [Internal, App, Pro],
    };
    for from in order {
        let p = unsafe { alloc_from(from, layout) };
        if !p.is_null() {
            note(is_external(p), layout.size());
            return p;
        }
    }
    core::ptr::null_mut()
}

/// Back to whichever heap `ptr` came from.
unsafe fn dealloc_any(ptr: *mut u8, layout: Layout) {
    unnote(is_external(ptr), layout.size());
    unsafe {
        if in_app_half(ptr) {
            GlobalAlloc::dealloc(&APP_HEAP, ptr, layout)
        } else {
            GlobalAlloc::dealloc(&HEAP, ptr, layout)
        }
    }
}

pub struct Router;

unsafe impl GlobalAlloc for Router {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let limit = SMALL_LIMIT;
        if PRO_FORCE_INTERNAL.load(Relaxed) && Cpu::current() == Cpu::ProCpu {
            return unsafe { alloc_pref(layout, false) };
        }
        unsafe { alloc_pref(layout, layout.size() >= limit) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { dealloc_any(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Router = Router;

// ---------------------------------------------------------------------------------------------
// C allocator. Layout of a block: [total size: usize][payload ...], 4-byte aligned, as esp-alloc.

/// Bring-up: C allocations so far (MbedTLS's bignums allocate for most operations).
#[cfg(feature = "bringup")]
pub static C_ALLOCS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

unsafe fn c_alloc(size: usize, external_first: bool, internal_only: bool) -> *mut u8 {
    #[cfg(feature = "bringup")]
    C_ALLOCS.fetch_add(1, Relaxed);
    let total = size + 4;
    let layout = unsafe { Layout::from_size_align_unchecked(total, 4) };
    let p = if internal_only {
        let p = unsafe { HEAP.alloc_caps(MemoryCapability::Internal.into(), layout) };
        if !p.is_null() {
            note(false, total);
        }
        p
    } else {
        unsafe { alloc_pref(layout, external_first) }
    };
    if p.is_null() {
        return p;
    }
    unsafe {
        p.cast::<usize>().write(total);
        p.add(4)
    }
}

#[inline]
fn c_external_first(size: usize) -> bool {
    match C_POLICY.load(Relaxed) {
        1 => false,
        2 => true,
        _ => size >= SMALL_LIMIT,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn malloc(size: usize) -> *mut u8 {
    unsafe { c_alloc(size, c_external_first(size), false) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn malloc_internal(size: usize) -> *mut u8 {
    unsafe { c_alloc(size, false, true) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn free(ptr: *mut u8) {
    if ptr.is_null() {
        return;
    }
    unsafe {
        let p = ptr.sub(4);
        let total = p.cast::<usize>().read();
        dealloc_any(p, Layout::from_size_align_unchecked(total, 4));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn free_internal(ptr: *mut u8) {
    unsafe { free(ptr) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn calloc(number: u32, size: usize) -> *mut u8 {
    let total = number as usize * size;
    unsafe {
        let p = malloc(total);
        if !p.is_null() {
            core::ptr::write_bytes(p, 0, total);
        }
        p
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn calloc_internal(number: u32, size: usize) -> *mut u8 {
    let total = number as usize * size;
    unsafe {
        let p = malloc_internal(total);
        if !p.is_null() {
            core::ptr::write_bytes(p, 0, total);
        }
        p
    }
}

unsafe fn c_realloc(ptr: *mut u8, new_size: usize, internal_only: bool) -> *mut u8 {
    unsafe {
        let p = if internal_only {
            malloc_internal(new_size)
        } else {
            malloc(new_size)
        };
        if !p.is_null() && !ptr.is_null() {
            let old = ptr.sub(4).cast::<usize>().read() - 4;
            core::ptr::copy_nonoverlapping(ptr, p, old.min(new_size));
            free(ptr);
        }
        p
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn realloc(ptr: *mut u8, new_size: usize) -> *mut u8 {
    unsafe { c_realloc(ptr, new_size, false) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn realloc_internal(ptr: *mut u8, new_size: usize) -> *mut u8 {
    unsafe { c_realloc(ptr, new_size, true) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn get_free_internal_heap_size() -> usize {
    internal_free()
}

/// Both heaps for `station::platform::SysInfo`.
pub fn info() -> station::platform::MemInfo {
    let (wi, we) = watermarks();
    let (fi, fe) = (internal_free(), external_free());
    station::platform::MemInfo {
        internal_free: fi as u32,
        internal_min_free: wi.min(fi) as u32,
        psram_free: fe as u32,
        psram_min_free: we.min(fe) as u32,
        psram_total: external_total() as u32,
    }
}

/// One log line with both heaps: free now and the low-water marks.
pub fn report(stage: &str) {
    let (wi, we) = watermarks();
    log::info!(
        "MEM {:<14} internal free {:>6} (min {:>6})  psram free {:>7} (min {:>7})  upper half free {:>7}",
        stage,
        internal_free(),
        wi.min(internal_free()),
        external_free(),
        we.min(external_free()),
        app_half_free()
    );
}

/// Bring-up, an image built with `STATION_MEMTAG=1`: every heap block that is alive, with its
/// size, the core that asked and the return addresses of the code that asked (`memtag`:
/// counts by core and region; `memtag dump`: `#T` lines for `tools/hw/memtag.py`). Recorded
/// through esp-alloc's hooks, so the blocks that esp-rtos and the radio driver take with
/// `esp_alloc::InternalMemory` (thread stacks, queues) are in it too. The table (8192 blocks,
/// 448 kB of the lower PSRAM half) is taken at start-up and is not counted in the heaps'
/// figures; recording costs a backtrace per allocation.
#[cfg(feature = "bringup")]
pub mod tag {
    use super::*;
    use core::sync::atomic::{AtomicPtr, AtomicU32};

    const CAP: usize = 8192;
    pub const PCS: usize = 12;
    #[derive(Clone, Copy)]
    #[repr(C)]
    pub struct Ent {
        pub ptr: u32,
        /// size, and the core in bit 31
        pub size: u32,
        pub pc: [u32; PCS],
    }
    static TABLE: AtomicPtr<Ent> = AtomicPtr::new(core::ptr::null_mut());
    /// Blocks not recorded: the table was full.
    pub static LOST: AtomicU32 = AtomicU32::new(0);

    pub fn init() {
        if option_env!("STATION_MEMTAG").is_none() {
            return;
        }
        let layout = Layout::from_size_align(CAP * size_of::<Ent>(), 4).unwrap();
        let p = unsafe { HEAP.alloc_caps(MemoryCapability::External.into(), layout) } as *mut Ent;
        if p.is_null() {
            return;
        }
        unsafe { core::ptr::write_bytes(p, 0, CAP) };
        TABLE.store(p, Relaxed);
    }

    fn home(ptr: u32) -> usize {
        ((ptr >> 2).wrapping_mul(2_654_435_761) >> 19) as usize & (CAP - 1)
    }

    fn add(p: *mut u8, size: usize) {
        let t = TABLE.load(Relaxed);
        if t.is_null() {
            return;
        }
        // No backtrace in an interrupt handler, nor near the bottom of the main stack (a
        // TLS handshake runs there; the walk's window spill and frames would overflow it):
        // such a block is recorded without its owner.
        #[allow(unused_mut)]
        let mut pc = [0u32; PCS];
        // (on Xtensa: the owners, a backtrace; the P4 records its blocks without them)
        #[cfg(target_arch = "xtensa")]
        let (ps, sp): (u32, u32);
        #[cfg(target_arch = "xtensa")]
        unsafe { core::arch::asm!("rsr.ps {0}", "mov {1}, a1", out(reg) ps, out(reg) sp) };
        #[cfg(target_arch = "xtensa")]
        let (lo, hi) = crate::stack::main_stack();
        #[cfg(target_arch = "xtensa")]
        let deep = (lo..hi).contains(&(sp as usize)) && (sp as usize) < lo + 6 * 1024;
        // (PS: INTLEVEL 0, EXCM clear, WOE set: the window spill of the walk works only there)
        #[cfg(target_arch = "xtensa")]
        if ps & 0xf == 0 && ps & (1 << 4) == 0 && ps & (1 << 18) != 0 && !deep {
            // (interrupts off: the walk rotates the register window to spill it, and an
            // interrupt taken half-way would save a rotated window)
            let ps_saved: u32;
            unsafe { core::arch::asm!("rsil {0}, 5", out(reg) ps_saved) };
            let bt = esp_backtrace::Backtrace::capture();
            unsafe { core::arch::asm!("wsr.ps {0}", "rsync", in(reg) ps_saved) };
            for (d, f) in pc.iter_mut().zip(bt.frames().iter()) {
                *d = f.program_counter() as u32;
            }
        }
        let core = (Cpu::current() == Cpu::AppCpu) as u32;
        let e = Ent {
            ptr: p as u32,
            size: size as u32 | core << 31,
            pc,
        };
        critical_section::with(|_| {
            let mut i = home(e.ptr);
            for _ in 0..CAP {
                let slot = unsafe { &mut *t.add(i) };
                if slot.ptr == 0 || slot.ptr == e.ptr {
                    *slot = e;
                    return;
                }
                i = (i + 1) & (CAP - 1);
            }
            LOST.fetch_add(1, Relaxed);
        });
    }

    fn remove(p: *mut u8) {
        let t = TABLE.load(Relaxed);
        if t.is_null() {
            return;
        }
        let ptr = p as u32;
        critical_section::with(|_| {
            let at = |i: usize| unsafe { &mut *t.add(i) };
            let mut i = home(ptr);
            let mut n = 0;
            while at(i).ptr != ptr {
                if at(i).ptr == 0 || n == CAP {
                    return;
                }
                i = (i + 1) & (CAP - 1);
                n += 1;
            }
            // backward-shift deletion: no tombstones
            let mut j = i;
            loop {
                j = (j + 1) & (CAP - 1);
                if at(j).ptr == 0 {
                    break;
                }
                let k = home(at(j).ptr);
                let stays = if i <= j {
                    i < k && k <= j
                } else {
                    i < k || k <= j
                };
                if !stays {
                    *at(i) = *at(j);
                    i = j;
                }
            }
            at(i).ptr = 0;
        });
    }

    #[unsafe(no_mangle)]
    fn _esp_alloc_alloc(
        _heap: &esp_alloc::EspHeap,
        _caps: enumset::EnumSet<MemoryCapability>,
        ptr: usize,
        size: usize,
    ) {
        if ptr != 0 {
            add(ptr as *mut u8, size);
        }
    }

    #[unsafe(no_mangle)]
    fn _esp_alloc_dealloc(_heap: &esp_alloc::EspHeap, ptr: usize, _size: usize) {
        remove(ptr as *mut u8);
    }

    /// The live blocks at this moment.
    pub fn snapshot() -> alloc::vec::Vec<Ent> {
        let t = TABLE.load(Relaxed);
        let mut v = alloc::vec::Vec::new();
        if t.is_null() || v.try_reserve_exact(CAP).is_err() {
            return v;
        }
        critical_section::with(|_| {
            for i in 0..CAP {
                let e = unsafe { *t.add(i) };
                if e.ptr != 0 {
                    v.push(e);
                }
            }
        });
        v
    }
}

/// `len` copies of `value` in internal RAM, for good: what a DMA or an interrupt handler uses,
/// sized at start-up (panics when it does not fit: the board could not run).
#[cfg(any(all(shared, not(board_soc = "esp32")), board_display = "rgb"))]
pub fn internal_slice<T: Copy>(len: usize, value: T) -> &'static mut [T] {
    let mut v = allocator_api2::vec::Vec::new_in(esp_alloc::InternalMemory);
    v.resize(len, value);
    v.leak()
}

/// A DMA buffer of `len` bytes in internal RAM and its descriptors, one for `chunk` bytes, for
/// good (as esp-hal's `dma_*_buffer!` make them in statics).
#[cfg(all(shared, not(board_soc = "esp32")))]
pub fn dma_buffer(
    len: usize,
    chunk: usize,
) -> (
    esp_hal::dma::aligned::DmaAlignedMut<'static, [esp_hal::dma::DmaDescriptor]>,
    esp_hal::dma::aligned::DmaAlignedMut<'static, [u8]>,
) {
    use esp_hal::dma::{DmaDescriptor, aligned::DmaAlignedMut};
    /// (whole cache lines on the P4, whose internal RAM is cached)
    #[derive(Clone, Copy)]
    #[cfg_attr(target_arch = "riscv32", repr(align(64)))]
    struct Line(#[allow(dead_code)] [u32; 16]);
    let lines = |bytes: usize| internal_slice(bytes.div_ceil(64), Line([0; 16])).as_mut_ptr();
    let n = len.div_ceil(chunk);
    // SAFETY: the lines' bytes, zeros first, as many as each slice takes
    let (descriptors, bytes) = unsafe {
        let d = lines(n * size_of::<DmaDescriptor>()).cast::<DmaDescriptor>();
        for i in 0..n {
            d.add(i).write(DmaDescriptor::EMPTY);
        }
        (
            core::slice::from_raw_parts_mut(d, n),
            core::slice::from_raw_parts_mut(lines(len).cast::<u8>(), len),
        )
    };
    (
        DmaAlignedMut::new(descriptors).unwrap(),
        DmaAlignedMut::new(bytes).unwrap(),
    )
}
