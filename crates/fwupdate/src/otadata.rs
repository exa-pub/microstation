//! The slot state machine on top of the ESP-IDF second-stage bootloader's `otadata`.
//!
//! # What the bootloader does (ESP-IDF v6.1 as bundled with espflash 4.7; rollback support
//! not compiled in)
//!
//! `otadata` is two flash sectors with one 32-byte entry at the start of each:
//! `seq` (4), `label` (20, unused by the bootloader), `state` (4), `crc` (4, over `seq`).
//! An entry is *usable* when `seq != 0xFFFFFFFF`, `state` is neither INVALID (3) nor ABORTED
//! (4), and the CRC matches. The bootloader takes the usable entry with the higher `seq`
//! (entry 0 on a tie) and starts slot `(seq - 1) % 2`; if that image fails verification
//! (header, checksum, SHA-256) it tries the other slot. With no usable entry it tries `ota_0`,
//! then `ota_1`, and if both entries are blank or have a bad CRC it writes entry 0 itself
//! (`seq` = slot + 1, state VALID). It never changes an entry otherwise: **the stock bootloader
//! does not roll back**. All of this is modelled in [`crate::sim::bootloader`] and was checked
//! against the real bootloader in m5emu (`emu/run.sh`).
//!
//! # What this module adds
//!
//! The 20 unused label bytes of an entry hold a *trial record*:
//!
//! ```text
//! entry offset
//!   4  magic "FWU1"
//!   8  tries: 32 bits, one is cleared at every boot of the image while it is on trial
//!  12  confirmed (0xFF -> 0x00 once the image has proved healthy)
//!  13  rejected  (0xFF -> reason code when the image is given up)
//!  14  reported  (0xFF -> 0x00 once the station has recorded the rollback)
//!  15  the version's pre-release rank (0xFF = a release; `crate::Version`)
//!  16  version of the image (4)
//!  20  tries allowed (1)   21  expected health level (1)   22  check (2): CRC of the fixed bytes
//! ```
//!
//! * **Activation** writes the entry of the *other* sector: erase, program bytes 4..32, read
//!   back, then program the four `seq` bytes, which is the commit: until they are complete the
//!   entry has no matching CRC and the bootloader keeps using the old one.
//! * **Every later change is a program without erase** (bits only go from 1 to 0): counting a
//!   boot, confirming, rejecting. A torn write leaves either the old or the new meaning.
//! * **Rejecting** an image programs its entry's `crc` (and then `seq`) to zero: the entry stops
//!   being usable and the bootloader returns to the other one, which was never touched.
//! * The image on trial calls [`boot_check`] first thing in `main`. At boot `tries + 1` without
//!   a confirmation it rejects itself and asks for a reset.
//!
//! At every instant at least one usable entry points to a complete, verified image, or (first
//! boot, both entries blank) the bootloader's own "try `ota_0`, then `ota_1`" applies.

use embedded_storage::nor_flash::MultiwriteNorFlash;

use crate::Version;
use crate::crc::{crc32, otadata_crc};
use crate::partition::{Layout, SECTOR, Slot};

pub const ENTRY_LEN: usize = 32;
const SEQ_NONE: u32 = u32::MAX;
/// `ota_state` values of ESP-IDF.
pub const STATE_VALID: u32 = 2;
pub const STATE_INVALID: u32 = 3;
pub const STATE_ABORTED: u32 = 4;
pub const STATE_UNDEFINED: u32 = u32::MAX;
const TRIAL_MAGIC: [u8; 4] = *b"FWU1";

/// A flash operation failed, or what was written did not read back.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SlotError {
    Flash,
    /// An otadata entry did not read back as written (the old entry is still in charge).
    Verify,
}

impl core::fmt::Display for SlotError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            SlotError::Flash => "flash access failed",
            SlotError::Verify => "boot selection did not read back as written",
        })
    }
}

/// Why an image on trial was given up.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RejectReason {
    /// The image ran but did not prove healthy in time (see [`crate::HealthMonitor`]).
    Unhealthy,
    /// The image was booted the allowed number of times and never confirmed (it crashes or
    /// hangs early).
    TriesExhausted,
    /// The bootloader refused the image and started the other slot.
    NotBootable,
    /// The image does not hold this board ([`crate::read_board`]); it gave itself up at once.
    WrongBoard,
    /// A reject was begun, the reason byte is not one of the above (interrupted write).
    Unknown,
}

impl RejectReason {
    const fn code(self) -> u8 {
        match self {
            RejectReason::Unhealthy => 0x01,
            RejectReason::TriesExhausted => 0x02,
            RejectReason::NotBootable => 0x04,
            RejectReason::WrongBoard => 0x08,
            RejectReason::Unknown => 0x00,
        }
    }

    const fn from_code(code: u8) -> RejectReason {
        match code {
            0x01 => RejectReason::Unhealthy,
            0x02 => RejectReason::TriesExhausted,
            0x04 => RejectReason::NotBootable,
            0x08 => RejectReason::WrongBoard,
            _ => RejectReason::Unknown,
        }
    }

    pub const fn text(self) -> &'static str {
        match self {
            RejectReason::Unhealthy => "did not come up healthy",
            RejectReason::TriesExhausted => "did not start properly",
            RejectReason::NotBootable => "was refused by the bootloader",
            RejectReason::WrongBoard => "is not for this board",
            RejectReason::Unknown => "was given up",
        }
    }

    /// For the state record.
    pub const fn to_u8(self) -> u8 {
        self.code()
    }

    pub const fn from_u8(code: u8) -> RejectReason {
        RejectReason::from_code(code)
    }
}

/// The trial record of an entry.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Trial {
    pub version: Version,
    /// Boots the image gets to confirm itself.
    pub max_tries: u8,
    /// Opaque to this module: the health level the image must reach
    /// ([`crate::Level`] as a number).
    pub expect: u8,
    /// Boots counted so far.
    pub used: u8,
    pub confirmed: bool,
    pub rejected: Option<RejectReason>,
    /// The rollback has been recorded by the station.
    pub reported: bool,
}

impl Trial {
    /// On trial: neither confirmed nor given up.
    pub fn pending(&self) -> bool {
        !self.confirmed && self.rejected.is_none()
    }
}

/// What a new entry says about its image.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TrialParams {
    pub version: Version,
    /// Boots the image gets to confirm itself (1..=32).
    pub max_tries: u8,
    pub expect: u8,
}

#[repr(align(4))]
#[derive(Clone, Copy)]
struct Aligned<const N: usize>([u8; N]);

/// One otadata entry, as read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Entry(pub [u8; ENTRY_LEN]);

impl Entry {
    fn word(&self, at: usize) -> u32 {
        u32::from_le_bytes([self.0[at], self.0[at + 1], self.0[at + 2], self.0[at + 3]])
    }

    pub fn seq(&self) -> u32 {
        self.word(0)
    }

    pub fn state(&self) -> u32 {
        self.word(24)
    }

    pub fn crc(&self) -> u32 {
        self.word(28)
    }

    /// Erased flash.
    pub fn is_blank(&self) -> bool {
        self.0.iter().all(|&b| b == 0xFF)
    }

    /// The bootloader's `bootloader_common_ota_select_invalid`.
    pub fn select_invalid(&self) -> bool {
        self.seq() == SEQ_NONE || self.state() == STATE_INVALID || self.state() == STATE_ABORTED
    }

    /// The bootloader's `bootloader_common_ota_select_valid`: this entry can select a slot.
    pub fn usable(&self) -> bool {
        !self.select_invalid() && self.crc() == otadata_crc(self.seq())
    }

    /// The slot a usable entry selects.
    pub fn slot(&self) -> Slot {
        Slot((self.seq().wrapping_sub(1) % 2) as u8)
    }

    /// The trial record in the label, if there is one.
    pub fn trial(&self) -> Option<Trial> {
        let b = &self.0;
        if b[4..8] != TRIAL_MAGIC || label_check(b) != [b[22], b[23]] {
            return None;
        }
        let max_tries = b[20];
        let used = self.word(8).count_zeros() as u8;
        Some(Trial {
            version: Version::from_parts(self.word(16), b[15]),
            max_tries,
            expect: b[21],
            used,
            confirmed: b[12] == 0x00,
            rejected: (b[13] != 0xFF).then(|| RejectReason::from_code(b[13])),
            reported: b[14] != 0xFF,
        })
    }

    fn compose(seq: u32, trial: Option<TrialParams>) -> Entry {
        let mut b = [0xFFu8; ENTRY_LEN];
        b[0..4].copy_from_slice(&seq.to_le_bytes());
        match trial {
            Some(t) => {
                b[4..8].copy_from_slice(&TRIAL_MAGIC);
                b[15] = t.version.rank();
                b[16..20].copy_from_slice(&t.version.numbers().to_le_bytes());
                b[20] = t.max_tries.clamp(1, 32);
                b[21] = t.expect;
                let check = label_check(&b);
                b[22..24].copy_from_slice(&check);
                // state stays UNDEFINED: "the bootloader makes no assumption", with or
                // without rollback support, and nothing ever has to rewrite it
            }
            None => b[24..28].copy_from_slice(&STATE_VALID.to_le_bytes()),
        }
        b[28..32].copy_from_slice(&otadata_crc(seq).to_le_bytes());
        Entry(b)
    }
}

/// Check bytes over the fixed part of a trial label (magic, version, tries allowed, level).
fn label_check(entry: &[u8; ENTRY_LEN]) -> [u8; 2] {
    let mut fixed = [0u8; 10];
    fixed[..4].copy_from_slice(&entry[4..8]);
    fixed[4..10].copy_from_slice(&entry[16..22]);
    let c = crc32(&fixed);
    [c as u8, (c >> 8) as u8]
}

impl core::fmt::Debug for Entry {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.is_blank() {
            return f.write_str("blank");
        }
        write!(
            f,
            "seq {:#x} state {:#x} crc {} {:?}",
            self.seq(),
            self.state(),
            if self.crc() == otadata_crc(self.seq()) {
                "ok"
            } else {
                "bad"
            },
            self.trial()
        )
    }
}

/// Both entries and the one the bootloader would use.
#[derive(Clone, Copy, Debug)]
pub struct OtaData {
    pub entries: [Entry; 2],
}

impl OtaData {
    pub fn read<F: MultiwriteNorFlash>(flash: &mut F, layout: &Layout) -> Result<Self, SlotError> {
        let mut entries = [Entry([0xFF; ENTRY_LEN]); 2];
        for (i, e) in entries.iter_mut().enumerate() {
            let mut buf = Aligned([0u8; ENTRY_LEN]);
            flash
                .read(layout.otadata + i as u32 * SECTOR, &mut buf.0)
                .map_err(|_| SlotError::Flash)?;
            *e = Entry(buf.0);
        }
        Ok(OtaData { entries })
    }

    /// The bootloader's `bootloader_common_get_active_otadata`: index of the usable entry with
    /// the higher sequence number (entry 0 on a tie).
    pub fn active(&self) -> Option<usize> {
        match (self.entries[0].usable(), self.entries[1].usable()) {
            (true, true) => Some((self.entries[1].seq() > self.entries[0].seq()) as usize),
            (true, false) => Some(0),
            (false, true) => Some(1),
            (false, false) => None,
        }
    }

    /// The slot the bootloader tries first (`None`: no usable entry, it tries `ota_0`).
    pub fn selected(&self) -> Option<Slot> {
        self.active().map(|i| self.entries[i].slot())
    }

    /// An image that was given up and not yet reported: (entry index, its record).
    fn unreported(&self) -> Option<(usize, Trial)> {
        self.entries.iter().enumerate().find_map(|(i, e)| {
            let t = e.trial()?;
            (t.rejected.is_some() && !t.confirmed && !t.reported).then_some((i, t))
        })
    }
}

/// An update that was undone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rollback {
    pub version: Version,
    pub reason: RejectReason,
}

/// What [`boot_check`] found, and what the firmware has to do about it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BootReport {
    /// The running image is the established one. `rolled_back`: an update was undone since
    /// the last report (pass the whole report to [`crate::Updater::open`], which records it).
    Normal { rolled_back: Option<Rollback> },
    /// The running image is new and on trial: this is boot `attempt` of `of`. Start normally,
    /// watch the health ([`crate::HealthMonitor`]) and confirm or reject.
    Trial {
        attempt: u8,
        of: u8,
        version: Version,
        /// The health level to reach, as stored at activation.
        expect: u8,
    },
    /// The running image used up its tries without confirming. It has been deselected:
    /// **reset now**, the bootloader starts the previous image.
    RollBackNow { version: Version },
}

fn io<T, E>(r: Result<T, E>) -> Result<T, SlotError> {
    r.map_err(|_| SlotError::Flash)
}

/// Clear bits of one word in place (no erase): `flash[addr..addr + 4] &= mask`.
/// Reads the word first and writes the combination, so it does not depend on the driver
/// implementing a program as AND.
fn clear_bits<F: MultiwriteNorFlash>(
    flash: &mut F,
    addr: u32,
    mask: [u8; 4],
) -> Result<(), SlotError> {
    let mut cur = Aligned([0u8; 4]);
    io(flash.read(addr, &mut cur.0))?;
    let mut new = cur;
    for (n, m) in new.0.iter_mut().zip(mask) {
        *n &= m;
    }
    if new.0 != cur.0 {
        io(flash.write(addr, &new.0))?;
    }
    Ok(())
}

fn entry_addr(layout: &Layout, index: usize) -> u32 {
    layout.otadata + index as u32 * SECTOR
}

/// Take entry `index` out of the bootloader's consideration, recording why.
fn deselect<F: MultiwriteNorFlash>(
    flash: &mut F,
    layout: &Layout,
    index: usize,
    reason: RejectReason,
) -> Result<(), SlotError> {
    let at = entry_addr(layout, index);
    // 1. the reason (kept if one is there already), so that a cut after this point is
    //    finished at the next boot
    //    (a reason byte torn by an earlier cut still has all bits of its code set, so
    //    programming the code again completes it; a complete one is left alone)
    let mut cur = Aligned([0u8; 4]);
    io(flash.read(at + 12, &mut cur.0))?;
    if !matches!(cur.0[1], 0x01 | 0x02 | 0x04) {
        clear_bits(flash, at + 12, [0xFF, reason.code(), 0xFF, 0xFF])?;
    }
    // 2. no CRC can match any more ...
    clear_bits(flash, at + 28, [0; 4])?;
    // 3. ... not even for the one sequence number whose CRC is zero
    clear_bits(flash, at, [0; 4])
}

/// Erase the sector of entry `index` and write `entry`; the sequence number goes last.
fn write_entry<F: MultiwriteNorFlash>(
    flash: &mut F,
    layout: &Layout,
    index: usize,
    entry: &Entry,
) -> Result<(), SlotError> {
    let at = entry_addr(layout, index);
    io(flash.erase(at, at + SECTOR))?;
    let mut buf = Aligned([0xFFu8; ENTRY_LEN]);
    buf.0[4..].copy_from_slice(&entry.0[4..]);
    io(flash.write(at + 4, &buf.0[4..]))?;
    let mut back = Aligned([0u8; ENTRY_LEN]);
    io(flash.read(at, &mut back.0))?;
    if back.0 != buf.0 {
        return Err(SlotError::Verify);
    }
    // the commit: four bytes
    let seq = Aligned([entry.0[0], entry.0[1], entry.0[2], entry.0[3]]);
    io(flash.write(at, &seq.0))?;
    io(flash.read(at, &mut back.0))?;
    if back.0 != entry.0 {
        return Err(SlotError::Verify);
    }
    Ok(())
}

/// Make `target` the slot the bootloader starts, with a trial record (a new image) or as an
/// established image (`None`). Writes the sector the bootloader is not using.
fn select<F: MultiwriteNorFlash>(
    flash: &mut F,
    layout: &Layout,
    target: Slot,
    trial: Option<TrialParams>,
) -> Result<(), SlotError> {
    let data = OtaData::read(flash, layout)?;
    let (index, base) = match data.active() {
        Some(a) => (1 - a, data.entries[a].seq()),
        None => (0, 0),
    };
    if base > u32::MAX - 4 {
        // 4 billion updates: not in this flash chip's lifetime
        return Err(SlotError::Verify);
    }
    // the smallest sequence number above the current one that maps to `target`
    let mut seq = base + 1;
    if seq.wrapping_sub(1) % 2 != target.0 as u32 {
        seq += 1;
    }
    write_entry(flash, layout, index, &Entry::compose(seq, trial))
}

/// The first thing the firmware does in `main`, before anything that could fail: count this
/// boot if the running image is on trial, undo the update if it used up its tries, notice an
/// update the bootloader refused. Needs no heap; uses about 200 bytes of stack plus whatever
/// the flash driver needs.
///
/// `running` is the slot this code runs from ([`Layout::slot_of_address`]).
pub fn boot_check<F: MultiwriteNorFlash>(
    flash: &mut F,
    layout: &Layout,
    running: Slot,
) -> Result<BootReport, SlotError> {
    let data = OtaData::read(flash, layout)?;
    if let Some(a) = data.active() {
        let entry = &data.entries[a];
        if let Some(t) = entry.trial().filter(|t| !t.confirmed) {
            if entry.slot() != running {
                // the bootloader refused the new image and fell back to this one
                deselect(flash, layout, a, RejectReason::NotBootable)?;
            } else if t.used >= t.max_tries {
                deselect(flash, layout, a, RejectReason::TriesExhausted)?;
                return Ok(BootReport::RollBackNow { version: t.version });
            } else if t.rejected.is_some() {
                // a reject by the health check that was interrupted: finish it
                deselect(flash, layout, a, RejectReason::Unhealthy)?;
                return Ok(BootReport::RollBackNow { version: t.version });
            } else {
                // count this boot: clear the lowest set bit of `tries`
                let tries = entry.word(8);
                let next = tries & tries.wrapping_sub(1);
                clear_bits(flash, entry_addr(layout, a) + 8, next.to_le_bytes())?;
                return Ok(BootReport::Trial {
                    attempt: t.used + 1,
                    of: t.max_tries,
                    version: t.version,
                    expect: t.expect,
                });
            }
        }
    }
    let data = OtaData::read(flash, layout)?;
    Ok(BootReport::Normal {
        rolled_back: data.unreported().map(|(_, t)| Rollback {
            version: t.version,
            reason: t.rejected.unwrap_or(RejectReason::Unknown),
        }),
    })
}

/// The running image has proved healthy: end its trial. `Ok(true)` if there was one.
pub fn confirm<F: MultiwriteNorFlash>(
    flash: &mut F,
    layout: &Layout,
    running: Slot,
) -> Result<bool, SlotError> {
    let data = OtaData::read(flash, layout)?;
    let Some(a) = data.active() else {
        return Ok(false);
    };
    let entry = &data.entries[a];
    match entry.trial() {
        Some(t) if entry.slot() == running && t.pending() => {
            clear_bits(flash, entry_addr(layout, a) + 12, [0x00, 0xFF, 0xFF, 0xFF])?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Give up the running image while it is on trial: the bootloader starts the previous image
/// at the next reset. `Ok(true)` if there was a trial to end; the caller resets then.
/// An established image cannot be rejected.
pub fn reject<F: MultiwriteNorFlash>(
    flash: &mut F,
    layout: &Layout,
    running: Slot,
    reason: RejectReason,
) -> Result<bool, SlotError> {
    let data = OtaData::read(flash, layout)?;
    let Some(a) = data.active() else {
        return Ok(false);
    };
    let entry = &data.entries[a];
    match entry.trial() {
        Some(t) if entry.slot() == running && !t.confirmed => {
            deselect(flash, layout, a, reason)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// The rollback [`boot_check`] reported has been recorded: do not report it again.
pub fn mark_reported<F: MultiwriteNorFlash>(
    flash: &mut F,
    layout: &Layout,
) -> Result<(), SlotError> {
    let data = OtaData::read(flash, layout)?;
    if let Some((i, _)) = data.unreported() {
        clear_bits(flash, entry_addr(layout, i) + 12, [0xFF, 0xFF, 0x00, 0xFF])?;
    }
    Ok(())
}

/// Before the other slot is erased: make sure the bootloader's choice is the running slot
/// (it is not after a fallback, or when otadata was never written), so that the slot about to
/// be overwritten is not the one a reset would try first.
pub fn settle<F: MultiwriteNorFlash>(
    flash: &mut F,
    layout: &Layout,
    running: Slot,
) -> Result<(), SlotError> {
    let data = OtaData::read(flash, layout)?;
    if data.selected() == Some(running) {
        return Ok(());
    }
    select(flash, layout, running, None)
}

/// Switch to the verified image in the other slot, on trial. The caller resets afterwards
/// (when the station is idle). Power-safe: until the last four bytes are programmed the
/// bootloader keeps starting the running image.
pub fn activate<F: MultiwriteNorFlash>(
    flash: &mut F,
    layout: &Layout,
    running: Slot,
    trial: TrialParams,
) -> Result<(), SlotError> {
    settle(flash, layout, running)?;
    select(flash, layout, running.other(), Some(trial))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_trial_record_keeps_the_pre_release() {
        let trial = |version| {
            Entry::compose(
                7,
                Some(TrialParams {
                    version,
                    max_tries: 3,
                    expect: 2,
                }),
            )
        };
        // a release leaves byte 15 erased, as records before pre-releases had it
        let e = trial(Version::new(1, 5, 0));
        assert_eq!(e.0[15], 0xFF);
        assert_eq!(e.trial().unwrap().version, Version::new(1, 5, 0));
        let rc = Version::rc(1, 5, 0, 4);
        assert_eq!(trial(rc).trial().unwrap().version, rc);
    }
}
