//! Raw NOR flash access: the [`BlockDevice`] trait the flash filesystem
//! is built on, and [`RamNor`], a RAM-backed simulator with strict NOR
//! semantics, wear and operation counters, and fault injection (power cuts
//! with torn writes, transient I/O errors, bad blocks).
//!
//! The trait is synchronous: flash operations on the ESP32 block the CPU
//! (and stall both cores while the cache is off), so there is nothing to
//! await. [`crate::flashfs::FlashFs`] yields to the executor between
//! filesystem operations instead.

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

/// Error of a [`BlockDevice`] operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockError {
    /// The transfer failed (bus error, timeout, power lost). Reported to
    /// the user as `Error::Io`; the filesystem does not retry.
    Io,
    /// The block could not be programmed or erased (worn out). The
    /// filesystem moves the data to another block and carries on.
    BadBlock,
    /// Block index, offset or length outside the device. A filesystem bug
    /// or a corrupted image; reported as `Error::Io`.
    OutOfRange,
}

impl fmt::Display for BlockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            BlockError::Io => "flash I/O error",
            BlockError::BadBlock => "bad flash block",
            BlockError::OutOfRange => "flash access out of range",
        })
    }
}

impl core::error::Error for BlockError {}

/// A NOR flash partition seen as `block_count` erase blocks of
/// `block_size` bytes.
///
/// What the firmware implementation must guarantee:
///
/// - **Geometry** is constant while mounted. `block_size` is the erase
///   granularity (4096 on the ESP32), at least 128, and a multiple of the
///   filesystem cache size; `block_count >= 2`.
/// - **`read`** fills `buf` with exactly the bytes last programmed (0xFF
///   after an erase). It never returns stale or partial data with `Ok`.
/// - **`write`** has NOR *program* semantics: it can only clear bits
///   (stored = old AND data). The filesystem only programs bytes it has
///   erased before, so a plain flash "page program" is correct. The call
///   must not return `Ok` before the data is physically programmed. The
///   filesystem reads back and compares every program itself, so the
///   implementation need not verify.
/// - **`erase`** sets the whole block to 0xFF and must not return `Ok`
///   before the erase has completed.
/// - **Alignment**: for `read`, `offset` and `buf.len()` are multiples of
///   `FlashConfig::read_size` (default 256); for `write`, of
///   `FlashConfig::prog_size` (default 16). Both defaults are multiples
///   of 4, the word alignment `esp-storage` wants. `offset + len <=
///   block_size`. A single `write` is at most `FlashConfig::cache_size`
///   bytes (default 256) but may start anywhere, i.e. it can straddle a
///   256-byte flash page boundary: the driver must split it into page
///   programs (the ESP32 ROM routines do). A single `read` may be up to
///   one whole block.
/// - **Buffers** come from the heap or from the caller of the filesystem
///   and may therefore live in PSRAM. PSRAM is unreachable while the ESP32
///   flash cache is disabled, so a driver that programs with the cache off
///   must copy `data` through a buffer in internal RAM (at most
///   `cache_size` bytes at a time), and the same for `buf` in `read` if
///   its read path also runs with the cache off.
/// - **Power loss** at any moment may leave the block being programmed or
///   erased in an arbitrary state, but must not disturb *other* blocks.
/// - **Exclusive access**: nothing else writes to the partition.
/// - `sync` must flush any write buffering of the driver (none on raw NOR;
///   the default does nothing).
///
/// Errors: return [`BlockError::BadBlock`] from `write`/`erase` when the
/// chip reports a program/erase failure for that block, and
/// [`BlockError::Io`] for everything else.
pub trait BlockDevice {
    /// Erase block size in bytes.
    fn block_size(&self) -> u32;
    /// Number of blocks.
    fn block_count(&self) -> u32;
    /// Read `buf.len()` bytes from `block` starting at `offset`.
    fn read(&mut self, block: u32, offset: u32, buf: &mut [u8]) -> Result<(), BlockError>;
    /// Program `data` into `block` at `offset` (bits can only go 1 -> 0).
    fn write(&mut self, block: u32, offset: u32, data: &[u8]) -> Result<(), BlockError>;
    /// Erase `block` to all 0xFF.
    fn erase(&mut self, block: u32) -> Result<(), BlockError>;
    /// Flush driver-level buffering, if any.
    fn sync(&mut self) -> Result<(), BlockError> {
        Ok(())
    }
}

impl<D: BlockDevice + ?Sized> BlockDevice for &mut D {
    fn block_size(&self) -> u32 {
        (**self).block_size()
    }
    fn block_count(&self) -> u32 {
        (**self).block_count()
    }
    fn read(&mut self, block: u32, offset: u32, buf: &mut [u8]) -> Result<(), BlockError> {
        (**self).read(block, offset, buf)
    }
    fn write(&mut self, block: u32, offset: u32, data: &[u8]) -> Result<(), BlockError> {
        (**self).write(block, offset, data)
    }
    fn erase(&mut self, block: u32) -> Result<(), BlockError> {
        (**self).erase(block)
    }
    fn sync(&mut self) -> Result<(), BlockError> {
        (**self).sync()
    }
}

/// Operation counters of a [`RamNor`]. All counters are cumulative; take
/// two snapshots and use [`NorStats::since`] to measure one operation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NorStats {
    /// Successful `read` calls and the bytes they returned.
    pub reads: u64,
    pub read_bytes: u64,
    /// Successful (complete) `write` calls and the bytes they programmed.
    pub progs: u64,
    pub prog_bytes: u64,
    /// Successful (complete) `erase` calls.
    pub erases: u64,
    pub syncs: u64,
    /// Programs that tried to turn a 0 bit back into 1 (number of calls
    /// and number of offending bytes). Must stay 0 with a correct
    /// filesystem.
    pub nor_violations: u64,
    pub nor_violation_bytes: u64,
    /// The same, but where the bytes were left behind by a program that a
    /// power cut interrupted. littlefs only checks the first `prog_size`
    /// bytes after the last commit for being erased (its forward CRC), so
    /// it can start a commit on top of the remains of a torn one; its
    /// read-back check then fails and it rewrites the metadata block
    /// elsewhere. Harmless by design, and rare with `prog_size >= 4`.
    pub torn_overwrites: u64,
    /// Calls with a block, offset or length outside the device.
    pub out_of_range: u64,
    /// Calls rejected because of injected faults (power lost, I/O error,
    /// bad block).
    pub failed_ops: u64,
}

impl NorStats {
    /// Counter differences `self - earlier`.
    pub fn since(&self, earlier: &NorStats) -> NorStats {
        NorStats {
            reads: self.reads - earlier.reads,
            read_bytes: self.read_bytes - earlier.read_bytes,
            progs: self.progs - earlier.progs,
            prog_bytes: self.prog_bytes - earlier.prog_bytes,
            erases: self.erases - earlier.erases,
            syncs: self.syncs - earlier.syncs,
            nor_violations: self.nor_violations - earlier.nor_violations,
            nor_violation_bytes: self.nor_violation_bytes - earlier.nor_violation_bytes,
            torn_overwrites: self.torn_overwrites - earlier.torn_overwrites,
            out_of_range: self.out_of_range - earlier.out_of_range,
            failed_ops: self.failed_ops - earlier.failed_ops,
        }
    }
}

/// Erase-count statistics over all blocks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Wear {
    pub min: u32,
    pub max: u32,
    pub mean: f32,
    pub total: u64,
    /// Blocks that were never erased.
    pub untouched: u32,
}

/// How a simulated bad block misbehaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadBlock {
    /// `write` fails with [`BlockError::BadBlock`].
    ProgError,
    /// `erase` fails with [`BlockError::BadBlock`].
    EraseError,
    /// `write` reports success but one bit of every programmed byte stays
    /// stuck at 0 (only a read-back can detect it).
    StuckBits,
}

/// How the operation that a power cut interrupts is left behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tear {
    /// One of the outcomes described on [`RamNor`], chosen from the seed.
    Random,
    /// The operation had not started: nothing changes.
    Nothing,
    /// The operation completed, but its caller never learns.
    Complete,
}

/// The kind of operation an injected I/O error applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultOp {
    Read,
    Prog,
    Erase,
    /// Program or erase, whichever comes.
    Mutation,
}

const GOOD: u8 = 0;
const BAD_PROG: u8 = 1;
const BAD_ERASE: u8 = 2;
const BAD_STUCK: u8 = 3;

/// RAM-backed NOR flash simulator.
///
/// - **NOR semantics**: `write` stores `old & data`; an attempt to set a
///   cleared bit is counted in [`NorStats::nor_violations`].
/// - **Wear**: per-block erase counters, [`RamNor::wear`].
/// - **Power cut**: [`RamNor::cut_power_after`] arms a cut at the N-th
///   program/erase from now. That operation is applied *partially* (see
///   below), it and every later call fail with [`BlockError::Io`] until
///   [`RamNor::reboot`]. Cloning a device (it is `Clone`) before a
///   scenario gives the "image at the time of the cut" workflow:
///   `let mut after = dev.clone(); after.reboot();`.
/// - A program on top of what a torn program left behind is counted in
///   [`NorStats::torn_overwrites`] instead of `nor_violations` (see there
///   for why littlefs does that).
/// - **Torn program**: chosen pseudo-randomly from the seed — nothing
///   written; a prefix of the bytes written with the next byte only
///   partially programmed; an arbitrary subset of the bits programmed over
///   the whole range (a page program interrupted mid-pulse); or everything
///   written.
/// - **Torn erase**: block untouched; a prefix erased; an arbitrary subset
///   of the bits erased; random garbage; or completely erased.
/// - **I/O errors**: [`RamNor::fail_after`] makes one later operation fail
///   without effect.
/// - **Bad blocks**: [`RamNor::set_bad_block`].
#[derive(Clone)]
pub struct RamNor {
    block_size: u32,
    block_count: u32,
    data: Vec<u8>,
    erase_counts: Vec<u32>,
    /// Per-block bad-block state; empty until the first bad block is set.
    bad: Vec<u8>,
    stats: NorStats,
    rng: u64,
    /// Program/erase operations left before the power cut.
    cut_in: Option<u64>,
    dead: bool,
    /// Pending injected I/O error: matching operations left before it.
    fail_in: Option<(FaultOp, u64)>,
    /// Byte ranges that an interrupted program left in an undefined state
    /// and that have not been erased since.
    torn: Vec<core::ops::Range<usize>>,
    tear: Tear,
}

impl RamNor {
    /// A fully erased device.
    ///
    /// # Panics
    /// If the geometry is empty or its size overflows `usize`.
    pub fn new(block_size: u32, block_count: u32) -> RamNor {
        let size = (block_size as usize)
            .checked_mul(block_count as usize)
            .expect("device size");
        assert!(block_size > 0 && block_count > 0, "empty device");
        RamNor {
            block_size,
            block_count,
            data: vec![0xFF; size],
            erase_counts: vec![0; block_count as usize],
            bad: Vec::new(),
            stats: NorStats::default(),
            rng: 0x9E37_79B9_7F4A_7C15,
            cut_in: None,
            dead: false,
            fail_in: None,
            torn: Vec::new(),
            tear: Tear::Random,
        }
    }

    /// A device holding `image` (its length must be a non-zero multiple of
    /// `block_size`). Wear counters start at zero.
    pub fn from_image(block_size: u32, image: Vec<u8>) -> Option<RamNor> {
        if block_size == 0 || image.is_empty() || !image.len().is_multiple_of(block_size as usize) {
            return None;
        }
        let block_count = u32::try_from(image.len() / block_size as usize).ok()?;
        let mut dev = RamNor::new(block_size, 1);
        dev.block_count = block_count;
        dev.erase_counts = vec![0; block_count as usize];
        dev.data = image;
        Some(dev)
    }

    /// The raw flash contents.
    pub fn image(&self) -> &[u8] {
        &self.data
    }

    /// Mutable access to the raw contents, for corruption tests. Bypasses
    /// NOR semantics and all counters.
    pub fn image_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }

    pub fn stats(&self) -> NorStats {
        self.stats
    }

    /// Zero the operation counters (wear counters are kept).
    pub fn reset_stats(&mut self) {
        self.stats = NorStats::default();
    }

    /// Number of completed program + erase operations so far. The index
    /// space of [`RamNor::cut_power_after`].
    pub fn mutations(&self) -> u64 {
        self.stats.progs + self.stats.erases
    }

    /// Erase counter of every block.
    pub fn erase_counts(&self) -> &[u32] {
        &self.erase_counts
    }

    /// Erase-count statistics (wear levelling quality).
    pub fn wear(&self) -> Wear {
        let mut min = u32::MAX;
        let mut max = 0;
        let mut total = 0u64;
        let mut untouched = 0;
        for &c in &self.erase_counts {
            min = min.min(c);
            max = max.max(c);
            total += c as u64;
            if c == 0 {
                untouched += 1;
            }
        }
        Wear {
            min,
            max,
            mean: total as f32 / self.erase_counts.len() as f32,
            total,
            untouched,
        }
    }

    /// Arm a power cut: `n` more program/erase operations complete, the
    /// one after that is torn. `seed` selects how it is torn.
    pub fn cut_power_after(&mut self, n: u64, seed: u64) {
        self.cut_in = Some(n);
        self.rng = seed ^ 0x9E37_79B9_7F4A_7C15 ^ n.wrapping_mul(0xD6E8_FEB8_6659_FD93);
        // Never start from the all-zero xorshift state.
        if self.rng == 0 {
            self.rng = 1;
        }
    }

    /// Choose how the interrupted operation is torn (default
    /// [`Tear::Random`]). The deterministic variants are for reproducing
    /// a failure and for comparisons with other implementations.
    pub fn set_tear(&mut self, tear: Tear) {
        self.tear = tear;
    }

    /// Program/erase operations left before the armed power cut, if any.
    pub fn power_cut_pending(&self) -> Option<u64> {
        self.cut_in
    }

    /// Disarm a pending power cut.
    pub fn cancel_power_cut(&mut self) {
        self.cut_in = None;
    }

    /// Disarm every pending fault (power cut and injected I/O error).
    pub fn clear_faults(&mut self) {
        self.cut_in = None;
        self.fail_in = None;
    }

    /// True after the power cut happened and before [`RamNor::reboot`].
    pub fn power_lost(&self) -> bool {
        self.dead
    }

    /// Power the device up again: the contents stay as the cut left them,
    /// wear counters and statistics are kept, pending faults are cleared.
    pub fn reboot(&mut self) {
        self.dead = false;
        self.cut_in = None;
        self.fail_in = None;
    }

    /// Make one operation fail with [`BlockError::Io`] without touching the
    /// flash: the one after `n` more operations of kind `op`.
    pub fn fail_after(&mut self, op: FaultOp, n: u64) {
        self.fail_in = Some((op, n));
    }

    /// Mark `block` as bad (or good again with `None`).
    pub fn set_bad_block(&mut self, block: u32, kind: Option<BadBlock>) {
        if block >= self.block_count {
            return;
        }
        if self.bad.is_empty() {
            self.bad = vec![GOOD; self.block_count as usize];
        }
        self.bad[block as usize] = match kind {
            None => GOOD,
            Some(BadBlock::ProgError) => BAD_PROG,
            Some(BadBlock::EraseError) => BAD_ERASE,
            Some(BadBlock::StuckBits) => BAD_STUCK,
        };
    }

    fn bad_state(&self, block: u32) -> u8 {
        self.bad.get(block as usize).copied().unwrap_or(GOOD)
    }

    fn next_u64(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next_u64() >> 16) as usize % n
        }
    }

    /// Byte range of an access, or `None` when it is outside the device.
    fn range(&mut self, block: u32, offset: u32, len: usize) -> Option<core::ops::Range<usize>> {
        let bs = self.block_size as usize;
        let ok = block < self.block_count && (offset as usize) <= bs && len <= bs - offset as usize;
        if !ok {
            self.stats.out_of_range += 1;
            return None;
        }
        let start = block as usize * bs + offset as usize;
        Some(start..start + len)
    }

    /// Common pre-checks. `Err` when the operation must fail untouched.
    fn gate(&mut self, op: FaultOp) -> Result<(), BlockError> {
        if self.dead {
            self.stats.failed_ops += 1;
            return Err(BlockError::Io);
        }
        if let Some((kind, n)) = self.fail_in {
            let matches = kind == op || (kind == FaultOp::Mutation && op != FaultOp::Read);
            if matches {
                if n == 0 {
                    self.fail_in = None;
                    self.stats.failed_ops += 1;
                    return Err(BlockError::Io);
                }
                self.fail_in = Some((kind, n - 1));
            }
        }
        Ok(())
    }

    /// True when this program/erase is the one the power cut interrupts.
    fn cut_now(&mut self) -> bool {
        match self.cut_in {
            Some(0) => {
                self.cut_in = None;
                self.dead = true;
                self.stats.failed_ops += 1;
                true
            }
            Some(n) => {
                self.cut_in = Some(n - 1);
                false
            }
            None => false,
        }
    }

    /// Program `data` over `range` with NOR semantics; returns the number
    /// of bytes where a 0 bit should have become 1, outside and inside
    /// areas left behind by a torn program.
    fn program(&mut self, range: core::ops::Range<usize>, data: &[u8], stuck: bool) -> (u64, u64) {
        let (mut bad, mut bad_torn) = (0, 0);
        let start = range.start;
        for (i, (cell, &d)) in self.data[range].iter_mut().zip(data).enumerate() {
            let new = *cell & d;
            if new != d {
                if self.torn.iter().any(|t| t.contains(&(start + i))) {
                    bad_torn += 1;
                } else {
                    bad += 1;
                }
            }
            *cell = if stuck { new & 0xFE } else { new };
        }
        (bad, bad_torn)
    }

    fn torn_program(&mut self, range: core::ops::Range<usize>, data: &[u8]) {
        let len = data.len();
        let mode = match self.tear {
            Tear::Random => self.below(4),
            Tear::Nothing => 0,
            Tear::Complete => 3,
        };
        if mode != 0 {
            self.torn.push(range.clone());
        }
        match mode {
            0 => {}
            1 => {
                // A prefix is complete, the next byte is half programmed.
                let k = self.below(len + 1);
                self.program(range.start..range.start + k, &data[..k], false);
                if k < len {
                    let keep = self.next_u64() as u8;
                    self.data[range.start + k] &= data[k] | keep;
                }
            }
            2 => {
                // Every byte got some of its bits.
                for (i, &d) in data.iter().enumerate() {
                    let keep = self.next_u64() as u8;
                    self.data[range.start + i] &= d | keep;
                }
            }
            _ => {
                self.program(range, data, false);
            }
        }
    }

    fn torn_erase(&mut self, range: core::ops::Range<usize>) {
        let len = range.len();
        let mode = match self.tear {
            Tear::Random => self.below(5),
            Tear::Nothing => 0,
            Tear::Complete => 4,
        };
        match mode {
            0 => {}
            1 => {
                let k = self.below(len + 1);
                self.data[range.start..range.start + k].fill(0xFF);
            }
            2 => {
                for i in range {
                    let set = self.next_u64() as u8;
                    self.data[i] |= set;
                }
            }
            3 => {
                for i in range {
                    self.data[i] = self.next_u64() as u8;
                }
            }
            _ => self.data[range].fill(0xFF),
        }
    }
}

impl BlockDevice for RamNor {
    fn block_size(&self) -> u32 {
        self.block_size
    }

    fn block_count(&self) -> u32 {
        self.block_count
    }

    fn read(&mut self, block: u32, offset: u32, buf: &mut [u8]) -> Result<(), BlockError> {
        let range = self
            .range(block, offset, buf.len())
            .ok_or(BlockError::OutOfRange)?;
        self.gate(FaultOp::Read)?;
        buf.copy_from_slice(&self.data[range]);
        self.stats.reads += 1;
        self.stats.read_bytes += buf.len() as u64;
        Ok(())
    }

    fn write(&mut self, block: u32, offset: u32, data: &[u8]) -> Result<(), BlockError> {
        let range = self
            .range(block, offset, data.len())
            .ok_or(BlockError::OutOfRange)?;
        self.gate(FaultOp::Prog)?;
        if self.cut_now() {
            self.torn_program(range, data);
            return Err(BlockError::Io);
        }
        let state = self.bad_state(block);
        if state == BAD_PROG {
            self.stats.failed_ops += 1;
            return Err(BlockError::BadBlock);
        }
        let (bad, bad_torn) = self.program(range, data, state == BAD_STUCK);
        if bad > 0 {
            self.stats.nor_violations += 1;
            self.stats.nor_violation_bytes += bad;
        }
        if bad_torn > 0 {
            self.stats.torn_overwrites += 1;
        }
        self.stats.progs += 1;
        self.stats.prog_bytes += data.len() as u64;
        Ok(())
    }

    fn erase(&mut self, block: u32) -> Result<(), BlockError> {
        let range = self
            .range(block, 0, self.block_size as usize)
            .ok_or(BlockError::OutOfRange)?;
        self.gate(FaultOp::Erase)?;
        if self.cut_now() {
            self.torn_erase(range);
            // The cells were stressed even though the erase did not finish.
            self.erase_counts[block as usize] += 1;
            return Err(BlockError::Io);
        }
        if self.bad_state(block) == BAD_ERASE {
            self.stats.failed_ops += 1;
            return Err(BlockError::BadBlock);
        }
        self.torn.retain(|t| !range.contains(&t.start));
        self.data[range].fill(0xFF);
        self.erase_counts[block as usize] += 1;
        self.stats.erases += 1;
        Ok(())
    }

    fn sync(&mut self) -> Result<(), BlockError> {
        if self.dead {
            self.stats.failed_ops += 1;
            return Err(BlockError::Io);
        }
        self.stats.syncs += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nor_semantics_and_counters() {
        let mut d = RamNor::new(256, 4);
        let mut buf = [0u8; 4];
        d.read(1, 8, &mut buf).unwrap();
        assert_eq!(buf, [0xFF; 4]);
        d.write(1, 8, &[0xF0, 0x0F, 0xAA, 0x55]).unwrap();
        d.read(1, 8, &mut buf).unwrap();
        assert_eq!(buf, [0xF0, 0x0F, 0xAA, 0x55]);
        assert_eq!(d.stats().nor_violations, 0);
        // Programming can only clear bits.
        d.write(1, 8, &[0xFF, 0x00, 0xAA, 0x55]).unwrap();
        d.read(1, 8, &mut buf).unwrap();
        assert_eq!(buf, [0xF0, 0x00, 0xAA, 0x55]);
        assert_eq!(d.stats().nor_violations, 1);
        assert_eq!(d.stats().nor_violation_bytes, 1);
        d.erase(1).unwrap();
        d.read(1, 8, &mut buf).unwrap();
        assert_eq!(buf, [0xFF; 4]);
        let s = d.stats();
        assert_eq!((s.reads, s.read_bytes), (4, 16));
        assert_eq!((s.progs, s.prog_bytes, s.erases), (2, 8, 1));
        assert_eq!(d.mutations(), 3);
        let w = d.wear();
        assert_eq!((w.min, w.max, w.total, w.untouched), (0, 1, 1, 3));
        assert_eq!(d.erase_counts(), &[0, 1, 0, 0]);
    }

    #[test]
    fn out_of_range_is_rejected() {
        let mut d = RamNor::new(256, 4);
        let mut buf = [0u8; 8];
        assert_eq!(d.read(4, 0, &mut buf), Err(BlockError::OutOfRange));
        assert_eq!(d.read(0, 252, &mut buf), Err(BlockError::OutOfRange));
        assert_eq!(d.write(0, 257, &[0]), Err(BlockError::OutOfRange));
        assert_eq!(d.erase(9), Err(BlockError::OutOfRange));
        assert_eq!(d.stats().out_of_range, 4);
        assert!(d.read(3, 248, &mut buf).is_ok());
    }

    #[test]
    fn power_cut_tears_and_kills() {
        let mut complete = 0;
        let mut partial = 0;
        let mut untouched = 0;
        for seed in 0..200 {
            let mut d = RamNor::new(256, 2);
            d.cut_power_after(1, seed);
            d.write(0, 0, &[0u8; 16]).unwrap();
            assert_eq!(d.write(0, 16, &[0u8; 64]), Err(BlockError::Io));
            assert!(d.power_lost());
            let mut buf = [0u8; 4];
            assert_eq!(d.read(0, 0, &mut buf), Err(BlockError::Io));
            assert_eq!(d.erase(1), Err(BlockError::Io));
            assert_eq!(d.sync(), Err(BlockError::Io));
            d.reboot();
            assert!(!d.power_lost());
            // The completed program survived; nothing outside the torn range changed.
            assert!(d.image()[..16].iter().all(|&b| b == 0));
            assert!(d.image()[80..].iter().all(|&b| b == 0xFF));
            let torn = &d.image()[16..80];
            let zeros = torn.iter().filter(|&&b| b == 0).count();
            let ones = torn.iter().filter(|&&b| b == 0xFF).count();
            if zeros == 64 {
                complete += 1;
            } else if ones == 64 {
                untouched += 1;
            } else {
                partial += 1;
            }
            assert_eq!(d.mutations(), 1);
        }
        assert!(complete > 10 && untouched > 10 && partial > 50);
    }

    #[test]
    fn torn_erase_variants() {
        let mut kinds = [0u32; 3];
        for seed in 0..200 {
            let mut d = RamNor::new(128, 2);
            d.write(1, 0, &[0u8; 128]).unwrap();
            d.cut_power_after(0, seed);
            assert_eq!(d.erase(1), Err(BlockError::Io));
            d.reboot();
            assert!(d.image()[..128].iter().all(|&b| b == 0xFF));
            let blk = &d.image()[128..];
            if blk.iter().all(|&b| b == 0) {
                kinds[0] += 1;
            } else if blk.iter().all(|&b| b == 0xFF) {
                kinds[1] += 1;
            } else {
                kinds[2] += 1;
            }
            assert_eq!(d.erase_counts()[1], 1);
        }
        assert!(kinds.iter().all(|&k| k > 10), "{kinds:?}");
    }

    #[test]
    fn io_errors_and_bad_blocks() {
        let mut d = RamNor::new(128, 4);
        d.fail_after(FaultOp::Prog, 1);
        d.write(0, 0, &[1]).unwrap();
        assert_eq!(d.write(0, 1, &[2]), Err(BlockError::Io));
        d.write(0, 1, &[2]).unwrap();
        assert_eq!(&d.image()[..2], &[1, 2]);

        d.set_bad_block(2, Some(BadBlock::ProgError));
        assert_eq!(d.write(2, 0, &[0]), Err(BlockError::BadBlock));
        d.set_bad_block(2, Some(BadBlock::EraseError));
        assert_eq!(d.erase(2), Err(BlockError::BadBlock));
        d.set_bad_block(2, Some(BadBlock::StuckBits));
        d.write(2, 0, &[0xFF]).unwrap();
        assert_eq!(d.image()[256], 0xFE);
        d.set_bad_block(2, None);
        d.erase(2).unwrap();
        d.write(2, 0, &[0xFF]).unwrap();
        assert_eq!(d.image()[256], 0xFF);
        assert_eq!(d.stats().failed_ops, 3);
    }

    #[test]
    fn images() {
        assert!(RamNor::from_image(128, vec![0; 100]).is_none());
        let mut d = RamNor::from_image(128, vec![0xFF; 384]).unwrap();
        assert_eq!(d.block_count(), 3);
        d.write(2, 4, &[7]).unwrap();
        let copy = d.clone();
        assert_eq!(copy.image()[260], 7);
    }
}
