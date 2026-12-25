//! OTA probe: a tiny firmware that runs the real `fwupdate` crate on the real flash driver
//! under the real second-stage bootloader (in m5emu). It prints which slot it runs from and
//! what the boot check found, installs the newest package it finds in a staging area of the
//! flash, and behaves as its build says (PROBE_BEHAVIOUR = good | crash | nonet).
#![no_std]
#![no_main]
#![feature(asm_experimental_arch)]

use embedded_io_async::{ErrorType, Read};
use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};
use esp_backtrace as _;
use esp_println::println;
use esp_storage::FlashStorage;
use fwupdate::{
    Approved, BoardId, BootReport, Config, Header, HealthConfig, HealthMonitor, Identity, Layout,
    Level, NoPacing, Origin, PageBuf, RejectReason, STATE_LEN, StateStore, Updater, Verdict,
    Version, boot_check,
};

// the application descriptor carries the probe's version, as the station's carries its own
esp_bootloader_esp_idf::esp_app_desc!(
    env!("PROBE_VERSION"),
    "otaprobe",
    esp_bootloader_esp_idf::BUILD_TIME,
    esp_bootloader_esp_idf::BUILD_DATE,
    esp_bootloader_esp_idf::ESP_IDF_COMPATIBLE_VERSION,
    esp_bootloader_esp_idf::MMU_PAGE_SIZE,
    0,
    u16::MAX,
    esp_bootloader_esp_idf::SECURE_VERSION
);

const VERSION: Version = Version::parse_or_panic(env!("PROBE_VERSION"));
const BEHAVIOUR: &str = env!("PROBE_BEHAVIOUR");
/// Packages wait here (the `storage` partition), one per MiB.
const STAGING: u32 = 0x85_0000;
const STAGING_STEP: u32 = 0x10_0000;
const STAGING_SLOTS: u32 = 4;
/// The state record lives in the first sector of the `kv` partition.
const RECORD: u32 = 0x82_0000;
/// A sector to try things on (the `crash` partition).
const SCRATCH: u32 = 0x84_0000;

fn flash() -> FlashStorage<'static> {
    // SAFETY: one core, synchronous use
    FlashStorage::new(unsafe { esp_hal::peripherals::FLASH::steal() })
}

/// The record in one flash sector (erase + write: good enough for a probe).
struct Record(FlashStorage<'static>);

#[repr(align(4))]
struct Aligned<const N: usize>([u8; N]);

impl StateStore for Record {
    type Error = esp_storage::FlashStorageError;

    async fn load(&mut self, buf: &mut [u8; STATE_LEN]) -> Result<bool, Self::Error> {
        let mut a = Aligned([0u8; STATE_LEN]);
        ReadNorFlash::read(&mut self.0, RECORD, &mut a.0)?;
        *buf = a.0;
        Ok(a.0.iter().any(|&b| b != 0xFF))
    }

    async fn store(&mut self, record: &[u8; STATE_LEN]) -> Result<(), Self::Error> {
        let a = Aligned(*record);
        NorFlash::erase(&mut self.0, RECORD, RECORD + 4096)?;
        NorFlash::write(&mut self.0, RECORD, &a.0)
    }
}

/// A package in the staging area as a byte stream.
struct Staged {
    flash: FlashStorage<'static>,
    pos: u32,
    end: u32,
}

impl ErrorType for Staged {
    type Error = embedded_io_async::ErrorKind;
}

impl Read for Staged {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        // word-aligned position and length, through an aligned buffer
        let mut a = Aligned([0u8; 512]);
        let n = buf.len().min(512).min((self.end - self.pos) as usize);
        if n == 0 {
            return Ok(0);
        }
        let start = self.pos & !3;
        let skip = (self.pos - start) as usize;
        let n = n.min(512 - skip);
        let len = (skip + n + 3) & !3;
        ReadNorFlash::read(&mut self.flash, start, &mut a.0[..len])
            .map_err(|_| embedded_io_async::ErrorKind::Other)?;
        buf[..n].copy_from_slice(&a.0[skip..skip + n]);
        self.pos += n as u32;
        Ok(n)
    }
}

fn block_on<T>(fut: impl core::future::Future<Output = T>) -> T {
    use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
    fn raw() -> RawWaker {
        fn no(_: *const ()) {}
        fn clone(_: *const ()) -> RawWaker {
            raw()
        }
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, no, no, no);
        RawWaker::new(core::ptr::null(), &VTABLE)
    }
    let waker = unsafe { Waker::from_raw(raw()) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = core::pin::pin!(fut);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

fn reset(why: &str) -> ! {
    println!("PROBE reset: {}", why);
    esp_hal::system::software_reset()
}

/// What a second program of an already programmed word does on this flash.
fn flash_semantics(f: &mut FlashStorage<'static>) {
    let mut a = Aligned([0u8; 4]);
    ReadNorFlash::read(f, SCRATCH, &mut a.0).unwrap();
    if a.0 != [0xFF; 4] {
        return; // done in an earlier boot
    }
    NorFlash::write(f, SCRATCH, &Aligned([0xF0, 0xF0, 0x0F, 0xFF]).0).unwrap();
    NorFlash::write(f, SCRATCH, &Aligned([0x3C, 0xFF, 0xF0, 0x55]).0).unwrap();
    ReadNorFlash::read(f, SCRATCH, &mut a.0).unwrap();
    let model = match a.0 {
        [0x30, 0xF0, 0x00, 0x55] => "AND (bits only clear, as on a NOR chip)",
        [0x3C, 0xFF, 0xF0, 0x55] => "OVERWRITE (not NOR-like)",
        _ => "OTHER",
    };
    println!("PROBE flash second program: {:02x?} = {}", a.0, model);
}

#[esp_hal::main]
fn main() -> ! {
    // m5emu resets CPENABLE to 0; esp-hal's exception entry saves the FPU unconditionally
    unsafe { core::arch::asm!("wsr.cpenable {0}", "rsync", in(reg) 1u32) };

    // ---- the boot check: before esp_hal::init, before anything that could fail
    let mut f = flash();
    let layout = Layout::from_partition_table(&mut f).expect("partition table");
    // MMU entry 0: the flash page the first mapped page of this image comes from
    let paddr = unsafe { ((0x3FF1_0000 as *const u32).read_volatile() & 0xff) << 16 };
    let slot = layout
        .slot_of_address(paddr)
        .expect("running from an app slot");
    let report = boot_check(&mut f, &layout, slot).expect("boot check");
    println!(
        "PROBE v{} ({}) slot={} paddr={:#x} report={:?}",
        VERSION,
        BEHAVIOUR,
        slot.label(),
        paddr,
        report
    );
    if let BootReport::RollBackNow { .. } = report {
        reset("rolling back");
    }
    if matches!(report, BootReport::Trial { .. }) && BEHAVIOUR == "crash" {
        reset("this build crashes on start");
    }

    let _peripherals = esp_hal::init(esp_hal::Config::default());
    flash_semantics(&mut f);

    let cfg = Config::new(Identity {
        image: BoardId::new("core2-v13").unwrap(),
        board: BoardId::new("core2-v13").unwrap(),
        chip_id: fwupdate::image::CHIP_ESP32,
        running: VERSION,
    });
    let mut buf = PageBuf::new();
    block_on(async {
        let mut up = Updater::open(f, Record(flash()), layout, cfg, slot, report).await;
        if let Some(failed) = up.state().failed {
            println!(
                "PROBE failed update on record: v{} {} (x{})",
                failed.version,
                failed.reason.text(),
                failed.count
            );
        }
        if let Some(trial) = up.trial() {
            let mut health = HealthMonitor::new(trial.expect, HealthConfig::default());
            health.reached(Level::Ui);
            if BEHAVIOUR != "nonet" {
                health.reached(Level::Wifi);
            }
            match health.poll(600) {
                Verdict::Confirm => {
                    up.confirm().await.expect("confirm");
                    println!("PROBE confirmed v{}", VERSION);
                }
                _ => {
                    up.reject(RejectReason::Unhealthy).await.expect("reject");
                    reset("no network: rejecting this firmware");
                }
            }
        }
        // ---- the newest package in the staging area that is newer than this firmware and
        //      has not failed before
        let mut best: Option<(u32, Header)> = None;
        let mut reader = flash();
        for i in 0..STAGING_SLOTS {
            let at = STAGING + i * STAGING_STEP;
            let mut head = Aligned([0u8; 128]);
            ReadNorFlash::read(&mut reader, at, &mut head.0).unwrap();
            let Ok(h) = Header::parse(&head.0) else {
                continue;
            };
            println!("PROBE staging {}: v{} {} bytes", i, h.version, h.image_len);
            let failed = up.state().failed.is_some_and(|f| f.version == h.version);
            if h.version > VERSION && !failed && best.is_none_or(|(_, b)| h.version > b.version) {
                best = Some((at, h));
            }
        }
        if let Some((at, h)) = best {
            println!("PROBE installing v{}", h.version);
            let mut src = Staged {
                flash: flash(),
                pos: at,
                end: at + h.package_len() as u32,
            };
            match up
                .install(
                    &mut src,
                    Origin::Owner,
                    &mut Approved,
                    &mut buf,
                    &mut NoPacing,
                )
                .await
            {
                Ok(_) => {
                    up.apply(Level::Wifi, &mut buf, &mut NoPacing)
                        .await
                        .expect("apply");
                    reset("switching to the new firmware");
                }
                Err(e) => println!("PROBE install failed: {}", e),
            }
        }
    });
    println!("PROBE idle v{} slot={}", VERSION, slot.label());
    loop {
        // sleep until an interrupt (none is enabled): no emulated CPU time is burnt
        unsafe { core::arch::asm!("waiti 0") };
    }
}
