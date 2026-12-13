//! Where things are in flash: the two application slots and the otadata partition, taken from
//! the ESP-IDF partition table (32-byte entries at 0x8000) or given by the caller.

use embedded_storage::nor_flash::ReadNorFlash;

pub const PARTITION_TABLE_OFFSET: u32 = 0x8000;
pub const PARTITION_TABLE_LEN: u32 = 0xC00;
/// The otadata partition is two sectors, one selection entry at the start of each.
pub const OTADATA_LEN: u32 = 0x2000;
pub const SECTOR: u32 = 4096;

/// A range of flash.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Region {
    pub offset: u32,
    pub len: u32,
}

impl Region {
    pub const fn contains(&self, addr: u32) -> bool {
        addr >= self.offset && addr - self.offset < self.len
    }
}

/// One of the two application slots: `Slot(0)` = `ota_0`, `Slot(1)` = `ota_1`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Slot(pub u8);

impl Slot {
    pub const OTA0: Slot = Slot(0);
    pub const OTA1: Slot = Slot(1);

    pub const fn other(self) -> Slot {
        Slot(self.0 ^ 1)
    }

    pub const fn label(self) -> &'static str {
        if self.0 == 0 { "ota_0" } else { "ota_1" }
    }
}

/// The flash layout the updater works with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Layout {
    /// Offset of the otadata partition (0x2000 bytes).
    pub otadata: u32,
    /// `ota_0` and `ota_1`.
    pub slots: [Region; 2],
}

/// Why the partition table could not be used.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LayoutError {
    /// The flash could not be read.
    Flash,
    /// No partition table at 0x8000.
    NoTable,
    /// The table lacks `otadata` (2 sectors), `ota_0` or `ota_1`, or has a factory app or more
    /// than two OTA slots (the slot arithmetic here is for exactly two).
    NotAb,
}

impl core::fmt::Display for LayoutError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            LayoutError::Flash => "flash read failed",
            LayoutError::NoTable => "no partition table",
            LayoutError::NotAb => "partition table has no A/B layout (otadata, ota_0, ota_1)",
        })
    }
}

impl Layout {
    pub const fn slot(&self, slot: Slot) -> Region {
        self.slots[slot.0 as usize]
    }

    /// The slot that contains flash address `addr` (for "which slot am I running from": pass
    /// the flash address the first mapped page of the running image comes from).
    pub fn slot_of_address(&self, addr: u32) -> Option<Slot> {
        (0..2u8)
            .map(Slot)
            .find(|s| self.slots[s.0 as usize].contains(addr))
    }

    /// Read the partition table at 0x8000. Entry: magic `AA 50`, type, subtype, offset (4),
    /// length (4), label (16), flags (4); the table ends at an `EB EB` (MD5) or `FF FF` entry.
    /// The MD5 is not checked here: the bootloader has done that before this code runs.
    pub fn from_partition_table<F: ReadNorFlash>(flash: &mut F) -> Result<Layout, LayoutError> {
        let mut otadata = None;
        let mut slots = [None; 2];
        let mut entry = [0u8; 32];
        let mut seen = 0;
        for i in 0..PARTITION_TABLE_LEN / 32 {
            flash
                .read(PARTITION_TABLE_OFFSET + i * 32, &mut entry)
                .map_err(|_| LayoutError::Flash)?;
            if entry[..2] != [0xAA, 0x50] {
                break;
            }
            seen += 1;
            let region = Region {
                offset: u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]),
                len: u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]),
            };
            match (entry[2], entry[3]) {
                // data, ota
                (1, 0) if region.len == OTADATA_LEN => otadata = Some(region.offset),
                // app, ota_0 / ota_1
                (0, sub @ (0x10 | 0x11)) => slots[(sub - 0x10) as usize] = Some(region),
                // app, factory / ota_2.. : not an A/B layout this code can drive
                (0, 0x00) | (0, 0x12..=0x1F) => return Err(LayoutError::NotAb),
                _ => {}
            }
        }
        if seen == 0 {
            return Err(LayoutError::NoTable);
        }
        match (otadata, slots) {
            (Some(otadata), [Some(a), Some(b)])
                if a.offset % SECTOR == 0 && b.offset % SECTOR == 0 && otadata % SECTOR == 0 =>
            {
                Ok(Layout {
                    otadata,
                    slots: [a, b],
                })
            }
            _ => Err(LayoutError::NotAb),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::{SimFlash, partition_table};

    #[test]
    fn reads_the_stations_table() {
        // firmware/partitions.csv
        let table = partition_table(&[
            ("nvs", 1, 2, 0x9000, 0x6000),
            ("otadata", 1, 0, 0xf000, 0x2000),
            ("phy_init", 1, 1, 0x11000, 0x1000),
            ("ota_0", 0, 0x10, 0x20000, 0x400000),
            ("ota_1", 0, 0x11, 0x420000, 0x400000),
            ("kv", 0x40, 0, 0x820000, 0x20000),
        ]);
        let mut flash = SimFlash::new(0x10000);
        flash.load(PARTITION_TABLE_OFFSET, &table);
        let layout = Layout::from_partition_table(&mut flash).unwrap();
        assert_eq!(layout.otadata, 0xf000);
        assert_eq!(
            layout.slot(Slot::OTA1),
            Region {
                offset: 0x420000,
                len: 0x400000
            }
        );
        assert_eq!(layout.slot_of_address(0x20000), Some(Slot::OTA0));
        assert_eq!(layout.slot_of_address(0x41FFFF), Some(Slot::OTA0));
        assert_eq!(layout.slot_of_address(0x430000), Some(Slot::OTA1));
        assert_eq!(layout.slot_of_address(0x820000), None);
        assert_eq!(Slot::OTA0.other(), Slot::OTA1);
    }

    #[test]
    fn refuses_other_layouts() {
        let mut flash = SimFlash::new(0x10000);
        assert_eq!(
            Layout::from_partition_table(&mut flash),
            Err(LayoutError::NoTable)
        );
        let factory = partition_table(&[
            ("otadata", 1, 0, 0xf000, 0x2000),
            ("factory", 0, 0, 0x10000, 0x100000),
            ("ota_0", 0, 0x10, 0x110000, 0x100000),
            ("ota_1", 0, 0x11, 0x210000, 0x100000),
        ]);
        flash.load(PARTITION_TABLE_OFFSET, &factory);
        assert_eq!(
            Layout::from_partition_table(&mut flash),
            Err(LayoutError::NotAb)
        );
        let single = partition_table(&[
            ("otadata", 1, 0, 0xf000, 0x2000),
            ("ota_0", 0, 0x10, 0x20000, 0x100000),
        ]);
        let mut flash = SimFlash::new(0x10000);
        flash.load(PARTITION_TABLE_OFFSET, &single);
        assert_eq!(
            Layout::from_partition_table(&mut flash),
            Err(LayoutError::NotAb)
        );
    }
}
