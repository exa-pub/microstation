//! Flash access: [`SafeFlash`] (erase and write with the other core held still) and on top of
//! it the data partition as a NOR block device for the flash filesystem (`vfs::FlashFs`).
//!
//! Every transfer of the block device goes through a word-aligned 4 KiB buffer in internal
//! RAM: while the flash is read or written through the ROM routines the cache may be off, so
//! neither the source nor the destination may be in PSRAM (where the filesystem's own buffers
//! live), and an unaligned buffer would make esp-storage put a sector on the stack. Unaligned
//! offsets and lengths are widened to whole words; padding a write with 0xFF leaves NOR cells
//! as they are.
use core::sync::atomic::{
    AtomicBool,
    Ordering::{Acquire, Release},
};

use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embedded_storage::nor_flash::{ErrorType, MultiwriteNorFlash, NorFlash, ReadNorFlash};
use esp_bootloader_esp_idf::partitions;
use esp_hal::system::{Cpu, CpuControl, is_running};
use esp_storage::{FlashStorage, FlashStorageError};
use station::platform::{BlockDevice, BlockError};

/// The flash chip, erased and written with the other core parked.
///
/// While a sector is erased or programmed the cache is off, so the other core must not run.
/// esp-storage can park it by itself (`multicore_auto_park`), but it parks and un-parks
/// outside its critical section: the parked core can be stopped while it holds the scheduler's
/// lock, and an interrupt taken on the writing core between "park" and "un-park" (the tick that
/// became pending during the operation, typically) then waits for that lock forever. That was
/// seen as a station that stops in the middle of a large upload, both cores inside
/// `esp_rtos::…::cross_core_yield_handler`. Here parking, the operation and un-parking are one
/// critical section on the writing core, which takes no lock the parked core could hold.
///
/// Every `SafeFlash` is a handle on one `FlashStorage`, made by the first `new` (the boot
/// check, before anything else runs): on the S3 esp-storage's probe of the chip's size (an
/// SPI1 RDID in `FlashStorage::new`) answers only the first time; later instances got a
/// capacity of 0 and every access was "out of bounds".
pub struct SafeFlash(());

/// The one driver (see [`SafeFlash`]). Every use is a synchronous call on the PRO core (the
/// settings store, the file system, the updater, the boot check before the APP core runs), so
/// two never overlap.
struct Dev(core::cell::UnsafeCell<Option<FlashStorage<'static>>>);
// SAFETY: see above
unsafe impl Sync for Dev {}
static DEV: Dev = Dev(core::cell::UnsafeCell::new(None));

impl SafeFlash {
    pub fn new(flash: esp_hal::peripherals::FLASH<'static>) -> Self {
        // SAFETY: see `Dev`
        let dev = unsafe { &mut *DEV.0.get() };
        if dev.is_none() {
            // SAFETY: the other core is still for every erase and write, by
            // `other_core_still`
            *dev = Some(unsafe { FlashStorage::new(flash).multicore_ignore() });
        }
        Self(())
    }

    fn dev(&mut self) -> &mut FlashStorage<'static> {
        // SAFETY: see `Dev`; set by `new`, never taken
        unsafe { (*DEV.0.get()).as_mut().unwrap_unchecked() }
    }

    /// Offset and length of the partition labelled `label`.
    pub fn partition(&mut self, label: &str) -> Option<(u32, u32)> {
        let mut table = [0u8; partitions::PARTITION_TABLE_MAX_LEN];
        let table = partitions::read_partition_table(self.dev(), &mut table)
            .inspect_err(|e| log::warn!("flash: partition table: {e:?}"))
            .ok()?;
        let e = table.iter().find(|e| e.label_as_str() == label)?;
        Some((e.offset(), e.len()))
    }
}

/// Erase and program operations since boot (each stops both cores for milliseconds: the
/// heartbeat prints the count, so that a log shows what a flow costs).
pub static FLASH_OPS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// For measurements (the bring-up console's `fstress ... stall`): use the old way.
pub static FORCE_STALL: AtomicBool = AtomicBool::new(false);
static HOLD_REQ: AtomicBool = AtomicBool::new(false);
static HOLDING: AtomicBool = AtomicBool::new(false);
static HOLDER_UP: AtomicBool = AtomicBool::new(false);
static HOLD_POKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Runs on the APP core's executor, for ever: stops that core at a task boundary when the
/// PRO core asks for it (see [`other_core_still`]).
#[embassy_executor::task]
pub async fn hold_task() -> ! {
    HOLDER_UP.store(true, Release);
    loop {
        HOLD_POKE.wait().await;
        if HOLD_REQ.load(Acquire) {
            hold(&HOLD_REQ, &HOLDING);
        }
    }
}

/// Mask this core's interrupts as a critical section does (Xtensa: up to level 3; RISC-V:
/// all, `mstatus.MIE`); the state for [`irq_restore`].
#[inline(always)]
fn irq_off() -> u32 {
    let ps: u32;
    // SAFETY: restored by `irq_restore`
    #[cfg(target_arch = "xtensa")]
    unsafe {
        core::arch::asm!("rsil {0}, 3", out(reg) ps)
    };
    #[cfg(target_arch = "riscv32")]
    unsafe {
        core::arch::asm!("csrrci {0}, mstatus, 8", out(reg) ps)
    };
    ps
}

#[inline(always)]
fn irq_restore(ps: u32) {
    #[cfg(target_arch = "xtensa")]
    unsafe {
        core::arch::asm!("wsr.ps {0}", "rsync", in(reg) ps)
    };
    #[cfg(target_arch = "riscv32")]
    if ps & 8 != 0 {
        unsafe { core::arch::asm!("csrsi mstatus, 8") };
    }
}

/// In RAM, touching RAM only: flash and cache are not used while this runs.
#[esp_hal::ram]
fn hold(req: &AtomicBool, holding: &AtomicBool) {
    let ps = irq_off();
    holding.store(true, Release);
    while req.load(Acquire) {}
    holding.store(false, Release);
    irq_restore(ps);
}

/// Run `f` with interrupts off on this core and the other core out of the way.
///
/// The APP core is asked to stop by itself: at a task boundary of its executor it waits in
/// RAM with its interrupts off. Stalling it at an arbitrary instruction (the only way before)
/// is not safe on silicon while it is working: it is stopped in the middle of cache accesses,
/// and the PRO core then hangs inside the flash operation (most likely the chip's
/// cache live lock; docs/decisions/vendored-crates.md).
///
/// So when the APP core does not stop within about a second the operation is **not done**
/// and fails with a time-out: a core that does not reach a task boundary for that long is in
/// the middle of work, which is exactly when stalling it hangs both. The file system, the
/// settings store and the updater report the error to whoever asked; nothing was written.
// (the waits below are the ones measured on the boards: plain loops, nothing added)
#[allow(clippy::missing_spin_loop)]
fn other_core_still<R>(f: impl FnOnce() -> R) -> Result<R, FlashStorageError> {
    FLASH_OPS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if HOLDER_UP.load(Acquire) && Cpu::current() == Cpu::ProCpu && !FORCE_STALL.load(Acquire) {
        // This core takes no interrupt from the request until the other core runs again: a
        // handler here that needs the other core (seen: the level-1 dispatcher spinning for
        // ever) would never return. No lock is held while waiting: the other core may still
        // need the critical section on its way to the task boundary.
        let ps = irq_off();
        HOLD_REQ.store(true, Release);
        HOLD_POKE.signal(());
        // (a frame of the UI can take 150 ms, a QR code 440 ms)
        let mut spins = 0u32;
        while !HOLDING.load(Acquire) && spins < 40_000_000 {
            spins += 1;
        }
        let mut f = Some(f);
        let r = match HOLDING.load(Acquire) {
            true => f.take().map(|f| f()),
            false => None,
        };
        HOLD_REQ.store(false, Release);
        while HOLDING.load(Acquire) {}
        irq_restore(ps);
        return match r {
            Some(r) => Ok(r),
            None => {
                log::warn!("flash: the APP core did not stop within a second: operation not done");
                Err(FlashStorageError::IoTimeout)
            }
        };
    }
    Ok(stalled(f))
}

/// The old way: only before the second core runs its executor (it is in its start-up code
/// then), and for the bring-up console's measurements.
fn stalled<R>(f: impl FnOnce() -> R) -> R {
    critical_section::with(|_| {
        // SAFETY: only the park bits of the other core are touched, and restored below
        let mut cpus = CpuControl::new(unsafe { esp_hal::peripherals::CPU_CTRL::steal() });
        let mut parked = None;
        for other in Cpu::other() {
            if is_running(other) {
                // SAFETY: this core takes no lock while the other one is parked (ROM flash
                // routines only), and un-parks it before interrupts are enabled again
                unsafe { cpus.park_core(other) };
                parked = Some(other);
            }
        }
        let r = f();
        if let Some(other) = parked {
            cpus.unpark_core(other);
        }
        r
    })
}

impl ErrorType for SafeFlash {
    type Error = FlashStorageError;
}

impl ReadNorFlash for SafeFlash {
    const READ_SIZE: usize = FlashStorage::READ_SIZE;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        self.dev().read_nor(offset, bytes)
    }

    fn capacity(&self) -> usize {
        // SAFETY: see `Dev`
        unsafe { (*DEV.0.get()).as_ref().map_or(0, |d| d.capacity()) }
    }
}

impl NorFlash for SafeFlash {
    const WRITE_SIZE: usize = FlashStorage::WRITE_SIZE;
    const ERASE_SIZE: usize = FlashStorage::ERASE_SIZE;

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        #[cfg(feature = "bringup")]
        log::info!("flash: program {} B at {offset:#x}", bytes.len());
        let dev = self.dev();
        other_core_still(|| dev.write_nor(offset, bytes))?
    }

    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        #[cfg(feature = "bringup")]
        log::info!("flash: erase {from:#x}..{to:#x}");
        let dev = self.dev();
        other_core_still(|| dev.erase(from, to))?
    }
}

impl MultiwriteNorFlash for SafeFlash {}

const BLOCK: u32 = 4096;

pub struct DataFlash {
    storage: SafeFlash,
    base: u32,
    blocks: u32,
    bounce: allocator_api2::vec::Vec<u32, esp_alloc::InternalMemory>,
}

impl DataFlash {
    /// Open the partition labelled `storage`. The flash peripheral is shared with the settings
    /// store (same core, same executor, synchronous calls: they never interleave).
    pub fn new() -> Option<Self> {
        let mut storage = SafeFlash::new(unsafe { esp_hal::peripherals::FLASH::steal() });
        let (base, len) = storage.partition("storage")?;
        log::info!("fs: data partition at {:#x}, {} KiB", base, len / 1024);
        let mut bounce = allocator_api2::vec::Vec::new_in(esp_alloc::InternalMemory);
        bounce.resize(BLOCK as usize / 4, 0u32);
        Some(Self {
            storage,
            base,
            blocks: len / BLOCK,
            bounce,
        })
    }

    fn bytes(buf: &mut allocator_api2::vec::Vec<u32, esp_alloc::InternalMemory>) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), buf.len() * 4) }
    }

    fn span(&self, block: u32, offset: u32, len: usize) -> Result<u32, BlockError> {
        if block >= self.blocks || offset as usize + len > BLOCK as usize {
            return Err(BlockError::Io);
        }
        Ok(self.base + block * BLOCK + offset)
    }
}

impl BlockDevice for DataFlash {
    fn block_size(&self) -> u32 {
        BLOCK
    }

    fn block_count(&self) -> u32 {
        self.blocks
    }

    fn read(&mut self, block: u32, offset: u32, buf: &mut [u8]) -> Result<(), BlockError> {
        let addr = self.span(block, offset, buf.len())?;
        let (start, end) = (addr & !3, (addr + buf.len() as u32 + 3) & !3);
        let bounce = &mut Self::bytes(&mut self.bounce)[..(end - start) as usize];
        self.storage
            .read(start, bounce)
            .map_err(|_| BlockError::Io)?;
        let skip = (addr - start) as usize;
        buf.copy_from_slice(&bounce[skip..skip + buf.len()]);
        Ok(())
    }

    fn write(&mut self, block: u32, offset: u32, data: &[u8]) -> Result<(), BlockError> {
        let addr = self.span(block, offset, data.len())?;
        let (start, end) = (addr & !3, (addr + data.len() as u32 + 3) & !3);
        let bounce = &mut Self::bytes(&mut self.bounce)[..(end - start) as usize];
        bounce.fill(0xFF);
        let skip = (addr - start) as usize;
        bounce[skip..skip + data.len()].copy_from_slice(data);
        NorFlash::write(&mut self.storage, start, bounce).map_err(|_| BlockError::Io)
    }

    fn erase(&mut self, block: u32) -> Result<(), BlockError> {
        let addr = self.span(block, 0, 0)?;
        NorFlash::erase(&mut self.storage, addr, addr + BLOCK).map_err(|_| BlockError::Io)
    }
}
