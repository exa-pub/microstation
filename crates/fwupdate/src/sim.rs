//! Host-side stand-ins (feature `sim`): a NOR flash with power-cut injection, a model of the
//! ESP-IDF second-stage bootloader's slot selection, an atomic state store, and builders for
//! application images, packages and partition tables.

extern crate std;

use core::cell::{Cell, RefCell};
use std::rc::Rc;
use std::vec::Vec;

use embedded_storage::nor_flash::{
    ErrorType, MultiwriteNorFlash, NorFlash, NorFlashError, NorFlashErrorKind, ReadNorFlash,
};
use sha2::{Digest, Sha256};

use crate::crc::otadata_crc;
use crate::otadata::{ENTRY_LEN, Entry, STATE_VALID};
use crate::package::{BoardId, Header};
use crate::partition::{Layout, SECTOR, Slot};
use crate::state::{STATE_LEN, StateStore};
use crate::{Version, image};

/// The power supply shared by the simulated devices: counts operations that change state and
/// can fail at a chosen one.
#[derive(Clone, Default)]
pub struct Power(Rc<PowerInner>);

#[derive(Default)]
struct PowerInner {
    ops: Cell<u64>,
    cut_at: Cell<Option<u64>>,
    seed: Cell<u64>,
    dead: Cell<bool>,
}

/// How the operation at which the power fails ends.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tear {
    /// Not started.
    Before,
    /// Partly done (the number picks how far and what the torn cells read).
    Partial(u64),
    /// Completed; the power fails right after.
    After,
}

enum Step {
    Run,
    Torn(Tear),
    Dead,
}

impl Power {
    pub fn new() -> Self {
        Self::default()
    }

    /// State-changing operations so far (erases, programs, record stores).
    pub fn ops(&self) -> u64 {
        self.0.ops.get()
    }

    /// Fail at operation number `op` (counted from 0, see [`Power::ops`]).
    pub fn cut_at(&self, op: u64, tear: Tear) {
        self.0.cut_at.set(Some(op));
        self.0.seed.set(match tear {
            Tear::Before => 0,
            Tear::After => 1,
            Tear::Partial(n) => 2 + n,
        });
    }

    /// The power is off: every access fails until [`Power::restore`].
    pub fn is_dead(&self) -> bool {
        self.0.dead.get()
    }

    /// Power on again; the cut is disarmed.
    pub fn restore(&self) {
        self.0.dead.set(false);
        self.0.cut_at.set(None);
    }

    fn step(&self) -> Step {
        if self.0.dead.get() {
            return Step::Dead;
        }
        let n = self.0.ops.get();
        self.0.ops.set(n + 1);
        if self.0.cut_at.get() == Some(n) {
            self.0.dead.set(true);
            return Step::Torn(match self.0.seed.get() {
                0 => Tear::Before,
                1 => Tear::After,
                s => Tear::Partial(s - 2),
            });
        }
        Step::Run
    }
}

/// The simulated flash failed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SimError {
    /// The power is off.
    PowerCut,
    /// Outside the chip, or not aligned.
    Bounds,
    /// An injected I/O error.
    Io,
}

impl NorFlashError for SimError {
    fn kind(&self) -> NorFlashErrorKind {
        match self {
            SimError::Bounds => NorFlashErrorKind::OutOfBounds,
            _ => NorFlashErrorKind::Other,
        }
    }
}

/// What the flash was asked to do.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct FlashStats {
    pub erases: u64,
    pub sectors_erased: u64,
    /// The most sectors a single erase call covered (each call is one uninterruptible stall
    /// on the device).
    pub max_sectors_per_erase: u64,
    pub programs: u64,
    pub bytes_programmed: u64,
    pub max_bytes_per_program: u64,
    pub bytes_read: u64,
    /// Programs that tried to turn a 0 bit back into 1 (a bug in the caller).
    pub violations: u64,
}

fn rng(state: &mut u64) -> u64 {
    // splitmix64
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// NOR flash in RAM: erase sets a 4 KiB sector to 0xFF, a program can only clear bits, both
/// can be torn by the [`Power`] supply. Word (4-byte) alignment is required for programs, as
/// on the ESP32.
pub struct SimFlash {
    data: Vec<u8>,
    power: Power,
    pub stats: FlashStats,
    /// Fail the n-th program from now with an I/O error (not a power cut).
    pub fail_program_in: Option<u64>,
}

impl SimFlash {
    /// An erased chip of `len` bytes with its own power supply.
    pub fn new(len: usize) -> Self {
        Self::with_power(len, Power::new())
    }

    pub fn with_power(len: usize, power: Power) -> Self {
        assert!(len.is_multiple_of(SECTOR as usize));
        SimFlash {
            data: std::vec![0xFF; len],
            power,
            stats: FlashStats::default(),
            fail_program_in: None,
        }
    }

    pub fn power(&self) -> Power {
        self.power.clone()
    }

    /// Put bytes into the chip directly (the factory programmer; not an operation).
    pub fn load(&mut self, offset: u32, bytes: &[u8]) {
        self.data[offset as usize..offset as usize + bytes.len()].copy_from_slice(bytes);
    }

    /// Look at the chip directly.
    pub fn peek(&self, offset: u32, len: usize) -> &[u8] {
        &self.data[offset as usize..offset as usize + len]
    }

    pub fn contents(&self) -> &[u8] {
        &self.data
    }

    fn range(&self, offset: u32, len: usize) -> Result<core::ops::Range<usize>, SimError> {
        let start = offset as usize;
        let end = start.checked_add(len).ok_or(SimError::Bounds)?;
        if end > self.data.len() {
            return Err(SimError::Bounds);
        }
        Ok(start..end)
    }
}

impl ErrorType for SimFlash {
    type Error = SimError;
}

impl ReadNorFlash for SimFlash {
    const READ_SIZE: usize = 1;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), SimError> {
        if self.power.is_dead() {
            return Err(SimError::PowerCut);
        }
        let r = self.range(offset, bytes.len())?;
        bytes.copy_from_slice(&self.data[r]);
        self.stats.bytes_read += bytes.len() as u64;
        Ok(())
    }

    fn capacity(&self) -> usize {
        self.data.len()
    }
}

impl NorFlash for SimFlash {
    const WRITE_SIZE: usize = 4;
    const ERASE_SIZE: usize = SECTOR as usize;

    fn erase(&mut self, from: u32, to: u32) -> Result<(), SimError> {
        if !from.is_multiple_of(SECTOR) || !to.is_multiple_of(SECTOR) || to < from {
            return Err(SimError::Bounds);
        }
        let r = self.range(from, (to - from) as usize)?;
        let tear = match self.power.step() {
            Step::Dead => return Err(SimError::PowerCut),
            Step::Run => None,
            Step::Torn(t) => Some(t),
        };
        let sectors = (to - from) as u64 / SECTOR as u64;
        self.stats.erases += 1;
        self.stats.sectors_erased += sectors;
        self.stats.max_sectors_per_erase = self.stats.max_sectors_per_erase.max(sectors);
        match tear {
            None | Some(Tear::After) => self.data[r].fill(0xFF),
            Some(Tear::Before) => {}
            Some(Tear::Partial(seed)) => {
                // some cells erased, some half way (random bits set), the rest untouched
                let mut s = seed;
                let cells = &mut self.data[r];
                let done = rng(&mut s) as usize % (cells.len() + 1);
                let fuzzy = (rng(&mut s) as usize % 64).min(cells.len() - done);
                cells[..done].fill(0xFF);
                for c in &mut cells[done..done + fuzzy] {
                    *c |= rng(&mut s) as u8;
                }
            }
        }
        if tear.is_some() {
            return Err(SimError::PowerCut);
        }
        Ok(())
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), SimError> {
        if !offset.is_multiple_of(4) || !bytes.len().is_multiple_of(4) {
            return Err(SimError::Bounds);
        }
        let r = self.range(offset, bytes.len())?;
        if let Some(n) = self.fail_program_in.as_mut() {
            if *n == 0 {
                self.fail_program_in = None;
                return Err(SimError::Io);
            }
            *n -= 1;
        }
        let tear = match self.power.step() {
            Step::Dead => return Err(SimError::PowerCut),
            Step::Run => None,
            Step::Torn(t) => Some(t),
        };
        self.stats.programs += 1;
        self.stats.bytes_programmed += bytes.len() as u64;
        self.stats.max_bytes_per_program = self.stats.max_bytes_per_program.max(bytes.len() as u64);
        let cells = &mut self.data[r];
        if cells.iter().zip(bytes).any(|(c, b)| c & b != *b) {
            self.stats.violations += 1;
        }
        match tear {
            None | Some(Tear::After) => {
                for (c, b) in cells.iter_mut().zip(bytes) {
                    *c &= b;
                }
            }
            Some(Tear::Before) => {}
            Some(Tear::Partial(seed)) => {
                // a prefix programmed, then one cell with only some of its bits cleared
                let mut s = seed;
                let done = rng(&mut s) as usize % bytes.len();
                for (c, b) in cells[..done].iter_mut().zip(bytes) {
                    *c &= b;
                }
                cells[done] &= bytes[done] | rng(&mut s) as u8;
            }
        }
        if tear.is_some() {
            return Err(SimError::PowerCut);
        }
        Ok(())
    }
}

impl MultiwriteNorFlash for SimFlash {}

/// The state record in RAM, atomic under power cuts, on the same supply as the flash.
#[derive(Clone)]
pub struct SimStore {
    record: Rc<RefCell<Option<[u8; STATE_LEN]>>>,
    power: Power,
    /// Number of `store` calls.
    pub stores: Rc<Cell<u64>>,
}

impl SimStore {
    pub fn new(power: Power) -> Self {
        SimStore {
            record: Rc::new(RefCell::new(None)),
            power,
            stores: Rc::new(Cell::new(0)),
        }
    }

    pub fn record(&self) -> Option<[u8; STATE_LEN]> {
        *self.record.borrow()
    }

    /// Forget the record (a station whose settings were wiped).
    pub fn wipe(&self) {
        *self.record.borrow_mut() = None;
    }
}

impl StateStore for SimStore {
    type Error = SimError;

    async fn load(&mut self, buf: &mut [u8; STATE_LEN]) -> Result<bool, SimError> {
        if self.power.is_dead() {
            return Err(SimError::PowerCut);
        }
        match *self.record.borrow() {
            Some(r) => {
                *buf = r;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn store(&mut self, record: &[u8; STATE_LEN]) -> Result<(), SimError> {
        self.stores.set(self.stores.get() + 1);
        match self.power.step() {
            Step::Dead => Err(SimError::PowerCut),
            Step::Run => {
                *self.record.borrow_mut() = Some(*record);
                Ok(())
            }
            // atomic: the old record or the new one
            Step::Torn(Tear::After) => {
                *self.record.borrow_mut() = Some(*record);
                Err(SimError::PowerCut)
            }
            Step::Torn(Tear::Partial(n)) if n % 2 == 1 => {
                *self.record.borrow_mut() = Some(*record);
                Err(SimError::PowerCut)
            }
            Step::Torn(_) => Err(SimError::PowerCut),
        }
    }
}

/// What the second-stage bootloader did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Boot {
    /// The slot whose image was started.
    pub slot: Slot,
    /// The bootloader wrote otadata entry 0 itself (both entries were blank or damaged).
    pub wrote_otadata: bool,
    /// Images it verified and refused before it found this one.
    pub refused: u8,
}

/// A model of the ESP-IDF second-stage bootloader (v6.1, the binary espflash 4.7 flashes: no
/// factory app, two OTA slots, `CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE` off): which image it
/// starts for the current flash contents. `None`: nothing bootable — a bricked device.
///
/// Follows `bootloader_utility_get_selected_boot_partition` and
/// `bootloader_utility_load_boot_image`: the usable otadata entry with the higher sequence
/// number selects slot `(seq - 1) % 2`; candidates are tried from that slot downwards, then
/// upwards; an image is accepted if its structure, chip id, checksum and appended SHA-256
/// are right; with both entries blank or damaged entry 0 is written for the slot that booted.
pub fn bootloader(flash: &mut SimFlash, layout: &Layout, chip_id: u16) -> Option<Boot> {
    let entry = |flash: &SimFlash, i: u32| {
        let mut raw = [0u8; ENTRY_LEN];
        raw.copy_from_slice(flash.peek(layout.otadata + i * SECTOR, ENTRY_LEN));
        Entry(raw)
    };
    let e = [entry(flash, 0), entry(flash, 1)];
    let mut initial = false;
    let start: i32 = if e[0].select_invalid() && e[1].select_invalid() {
        // "No factory image, trying OTA 0"
        initial = e
            .iter()
            .all(|x| x.seq() == u32::MAX || x.crc() != otadata_crc(x.seq()));
        0
    } else {
        let data = crate::otadata::OtaData { entries: e };
        match data.active() {
            Some(a) => e[a].slot().0 as i32,
            // "ota data partition invalid and no factory, will try all partitions"
            None => -1,
        }
    };
    let order = (0..=start).rev().chain(start + 1..2);
    let mut refused = 0;
    for i in order {
        let region = layout.slots[i as usize];
        let ok = match image::validate(flash.peek(region.offset, region.len as usize)) {
            Ok(info) => info.chip_id == chip_id && info.len <= region.len,
            Err(_) => false,
        };
        if !ok {
            refused += 1;
            continue;
        }
        if initial {
            // set_actual_ota_seq(): erase the sector, write {seq, 0xFF.., VALID, crc}
            let seq = i as u32 + 1;
            let mut raw = [0xFFu8; ENTRY_LEN];
            raw[0..4].copy_from_slice(&seq.to_le_bytes());
            raw[24..28].copy_from_slice(&STATE_VALID.to_le_bytes());
            raw[28..32].copy_from_slice(&otadata_crc(seq).to_le_bytes());
            let sector = std::vec![0xFFu8; SECTOR as usize];
            flash.load(layout.otadata, &sector);
            flash.load(layout.otadata, &raw);
        }
        return Some(Boot {
            slot: Slot(i as u8),
            wrote_otadata: initial,
            refused,
        });
    }
    None
}

/// A valid application image for `chip_id` with three segments and about `payload` bytes of
/// pseudo-random data derived from `seed` (different seeds give different images).
pub fn test_image(chip_id: u16, seed: u64, payload: usize) -> Vec<u8> {
    build_image(chip_id, seed, payload, None)
}

/// The same with an application descriptor that reports `version`, as real station images
/// have (`esp_app_desc!()`).
pub fn test_image_versioned(chip_id: u16, seed: u64, payload: usize, version: &str) -> Vec<u8> {
    build_image(chip_id, seed, payload, Some(version))
}

fn build_image(chip_id: u16, seed: u64, payload: usize, version: Option<&str>) -> Vec<u8> {
    let mut s = seed ^ 0x1234_5678_9ABC_DEF0;
    let mut img = std::vec![0u8; image::IMAGE_HEADER_LEN];
    img[0] = image::IMAGE_MAGIC;
    img[1] = 3;
    img[2] = 0x02; // DIO
    img[3] = 0x40; // 16 MB, 40 MHz
    img[4..8].copy_from_slice(&0x4008_0000u32.to_le_bytes());
    img[8] = 0xEE;
    img[12..14].copy_from_slice(&chip_id.to_le_bytes());
    img[23] = 1;
    let mut checksum = 0xEFu8;
    let sizes = [
        payload / 2,
        payload / 3,
        payload - payload / 2 - payload / 3,
    ];
    for (n, size) in sizes.iter().enumerate() {
        let len = (size + 3) & !3;
        img.extend_from_slice(&(0x3F40_0020u32 + (n as u32) * 0x10_0000).to_le_bytes());
        img.extend_from_slice(&(len as u32).to_le_bytes());
        for i in 0..len {
            let mut b = rng(&mut s) as u8;
            if let (0, Some(version)) = (n, version) {
                // esp_app_desc_t: magic, 12 bytes, version[32], ...
                match i {
                    0..4 => b = 0xABCD_5432u32.to_le_bytes()[i],
                    4..16 => b = 0,
                    16..48 => b = version.as_bytes().get(i - 16).copied().unwrap_or(0),
                    _ => {}
                }
            }
            checksum ^= b;
            img.push(b);
        }
    }
    while img.len() % 16 != 15 {
        img.push(0);
    }
    img.push(checksum);
    let hash = Sha256::digest(&img);
    img.extend_from_slice(&hash);
    img
}

/// Wrap an application image into a package without a trailer, as they were when each board had its
/// own image (`id`).
pub fn package(id: &str, version: Version, min_from: Version, image: &[u8]) -> Vec<u8> {
    package_with_trailer(id, version, min_from, image, &[])
}

/// The trailer that says which boards the image holds (ids with a space between).
pub fn boards_trailer(boards: &str) -> Vec<u8> {
    let mut out = crate::package::RECORD_BOARDS.to_le_bytes().to_vec();
    out.extend_from_slice(&(boards.len() as u16).to_le_bytes());
    out.extend_from_slice(boards.as_bytes());
    out
}

/// Wrap an application image into a package with `trailer` between header and image.
pub fn package_with_trailer(
    id: &str,
    version: Version,
    min_from: Version,
    image: &[u8],
    trailer: &[u8],
) -> Vec<u8> {
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(&Sha256::digest(image));
    let header = Header {
        image: BoardId::new(id).expect("image id"),
        version,
        min_from,
        image_len: image.len() as u32,
        sha256,
        build: Header::build_tag(&std::format!("{version}")),
        trailer_len: trailer.len() as u32,
    };
    let mut out = header.encode().to_vec();
    out.extend_from_slice(trailer);
    out.extend_from_slice(image);
    out
}

/// A binary partition table from `(label, type, subtype, offset, length)` rows.
pub fn partition_table(rows: &[(&str, u8, u8, u32, u32)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (label, ty, sub, offset, len) in rows {
        let mut e = [0u8; 32];
        e[0] = 0xAA;
        e[1] = 0x50;
        e[2] = *ty;
        e[3] = *sub;
        e[4..8].copy_from_slice(&offset.to_le_bytes());
        e[8..12].copy_from_slice(&len.to_le_bytes());
        e[12..12 + label.len()].copy_from_slice(label.as_bytes());
        out.extend_from_slice(&e);
    }
    out.extend_from_slice(&[0xFF; 32]);
    out
}

/// Drive a future that never really waits (everything in this crate's tests completes without
/// an executor: the simulated devices answer at once).
pub fn block_on<T>(fut: impl core::future::Future<Output = T>) -> T {
    use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
    fn raw() -> RawWaker {
        fn no(_: *const ()) {}
        fn clone(_: *const ()) -> RawWaker {
            raw()
        }
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, no, no, no);
        RawWaker::new(core::ptr::null(), &VTABLE)
    }
    // SAFETY: the vtable functions do nothing and the data pointer is never used
    let waker = unsafe { Waker::from_raw(raw()) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = core::pin::pin!(fut);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
    }
}
