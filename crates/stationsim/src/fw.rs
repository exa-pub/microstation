//! The firmware side of the simulated device, for the self-update: a flash chip with the
//! board's real partition table, the model of the second-stage bootloader that picks the
//! slot at every power-on, and application images that say which version they are.
//!
//! A [`World`] has none of this until [`World::fw_install`] is called: without it the mock
//! platform hands the station no `UpdateParts` and the feature is absent, as on a board
//! whose flash has no A/B layout.

use std::cell::RefCell;
use std::rc::Rc;

use embedded_storage::nor_flash::{ErrorType, MultiwriteNorFlash, NorFlash, ReadNorFlash};
use fwupdate::image::{app_desc_version, chip_of_soc, CHIP_ESP32};
use fwupdate::sim::{bootloader, package, partition_table, test_image_versioned, SimError};
use fwupdate::{boot_check, BootReport, Layout, Slot, Version};

use crate::World;
use station::platform::{BoardCaps, Net};
use station::update::UpdateParts;

use crate::SimPlatform;

/// One power-on as the bootloader and the boot check saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FwBoot {
    /// The slot the bootloader started.
    pub slot: Slot,
    /// The version of the image in it.
    pub version: Version,
    /// What the boot check found.
    pub report: BootReport,
}

/// The simulated flash chip and what happened to it.
pub struct FwWorld {
    /// The chip (16 MiB on the Core2, 8 MiB on the e-paper board).
    pub flash: fwupdate::sim::SimFlash,
    /// Where the slots are (read from the partition table in the chip).
    pub layout: Layout,
    /// The id packages must carry: here the board's (firmware/images.txt has the real images).
    pub board: &'static str,
    /// The chip id images must carry.
    pub chip_id: u16,
    /// Every power-on so far.
    pub boots: Vec<FwBoot>,
}

impl FwBoot {
    /// The image is new and has not proved itself yet.
    pub fn on_trial(&self) -> bool {
        matches!(self.report, BootReport::Trial { .. })
    }
}

/// `1.4.0` as a version, if it is one.
pub fn fw_version(text: &str) -> Option<Version> {
    Version::parse(text).filter(|v| !v.is_none())
}

/// The board id of a preset.
pub fn board_id(caps: &BoardCaps) -> &'static str {
    caps.id
}

/// An application image for the board that reports `version` (about 150 kB; another
/// `seed` gives another image of the same version).
pub fn fw_image(caps: &BoardCaps, version: &str, seed: u64) -> Vec<u8> {
    let chip = chip_of_soc(caps.chip).unwrap_or(CHIP_ESP32);
    test_image_versioned(chip, seed, 150_000, version)
}

/// The package (`*.gbfw`) of [`fw_image`].
pub fn fw_package(caps: &BoardCaps, version: &str, seed: u64) -> Vec<u8> {
    let v = fw_version(version).expect("a version like 1.2.3");
    package(
        board_id(caps),
        v,
        Version::NONE,
        &fw_image(caps, version, seed),
    )
}

/// The manifest that lists packages made by [`fw_package`]: `(version, seed)` each, with the
/// file names `<board>-<version>.gbfw` next to the manifest.
pub fn fw_manifest(caps: &BoardCaps, releases: &[(&str, u64)]) -> String {
    let board = board_id(caps);
    let entries: Vec<String> = releases
        .iter()
        .map(|(version, seed)| {
            let pkg = fw_package(caps, version, *seed);
            let header = fwupdate::Header::parse(&pkg).expect("a package");
            let sha: String = header.sha256.iter().map(|b| format!("{b:02x}")).collect();
            format!(
                r#"{{"version":"{version}","url":"{board}-{version}.gbfw","size":{},"sha256":"{sha}"}}"#,
                pkg.len()
            )
        })
        .collect();
    format!(
        r#"{{"format":1,"board":"{board}","releases":[{}]}}"#,
        entries.join(",")
    )
}

impl World {
    /// Give the device a flash chip with the board's partition table and firmware `version`
    /// in `ota_0` (blank otadata, as after flashing by cable): from now on the station can
    /// update itself.
    pub fn fw_install(&self, version: &str) {
        let board = board_id(&self.caps);
        let chip_id = chip_of_soc(self.caps.chip).unwrap_or(CHIP_ESP32);
        let mut flash = fwupdate::sim::SimFlash::new(self.caps.flash_bytes as usize);
        // firmware/partitions-p4.csv, partitions.csv and partitions-8mb.csv
        let rows: &[(&str, u8, u8, u32, u32)] = if self.caps.chip == "ESP32-P4" {
            &[
                ("nvs", 1, 2, 0x9000, 0x6000),
                ("otadata", 1, 0, 0xF000, 0x2000),
                ("phy_init", 1, 1, 0x1_1000, 0x1000),
                ("ota_0", 0, 0x10, 0x2_0000, 0x60_0000),
                ("ota_1", 0, 0x11, 0x62_0000, 0x60_0000),
                ("kv", 0x40, 0, 0xC2_0000, 0x2_0000),
                ("crash", 0x40, 1, 0xC4_0000, 0x1_0000),
                ("storage", 1, 0x83, 0xC5_0000, 0x3B_0000),
            ]
        } else if self.caps.flash_bytes > 8 * 1024 * 1024 {
            &[
                ("nvs", 1, 2, 0x9000, 0x6000),
                ("otadata", 1, 0, 0xF000, 0x2000),
                ("phy_init", 1, 1, 0x1_1000, 0x1000),
                ("ota_0", 0, 0x10, 0x2_0000, 0x40_0000),
                ("ota_1", 0, 0x11, 0x42_0000, 0x40_0000),
                ("kv", 0x40, 0, 0x82_0000, 0x2_0000),
                ("crash", 0x40, 1, 0x84_0000, 0x1_0000),
                ("storage", 1, 0x83, 0x85_0000, 0x7B_0000),
            ]
        } else {
            &[
                ("nvs", 1, 2, 0x9000, 0x6000),
                ("otadata", 1, 0, 0xF000, 0x2000),
                ("phy_init", 1, 1, 0x1_1000, 0x1000),
                ("ota_0", 0, 0x10, 0x2_0000, 0x28_0000),
                ("ota_1", 0, 0x11, 0x2A_0000, 0x28_0000),
                ("kv", 0x40, 0, 0x52_0000, 0x2_0000),
                ("crash", 0x40, 1, 0x54_0000, 0x1_0000),
                ("storage", 1, 0x83, 0x55_0000, 0x2B_0000),
            ]
        };
        flash.load(0x8000, &partition_table(rows));
        let layout = Layout::from_partition_table(&mut flash).expect("an A/B partition table");
        flash.load(
            layout.slot(Slot::OTA0).offset,
            &fw_image(&self.caps, version, 1),
        );
        *self.fw.borrow_mut() = Some(FwWorld {
            flash,
            layout,
            board,
            chip_id,
            boots: Vec::new(),
        });
    }

    /// One power-on up to the end of the boot check: the bootloader picks a slot, the image
    /// in it counts its trial boot (and gives itself up when its tries are used: the reset
    /// that follows is done here too). `None`: no firmware flash, or nothing bootable.
    pub fn fw_power_on(&self) -> Option<FwBoot> {
        let mut guard = self.fw.borrow_mut();
        let fw = guard.as_mut()?;
        for _ in 0..4 {
            let layout = fw.layout;
            let boot = bootloader(&mut fw.flash, &layout, fw.chip_id)?;
            let region = layout.slot(boot.slot);
            let version = app_desc_version(fw.flash.peek(region.offset, 4096))
                .and_then(Version::parse)
                .unwrap_or(Version::NONE);
            let report = match boot_check(&mut fw.flash, &layout, boot.slot) {
                Ok(report) => report,
                Err(_) => BootReport::Normal { rolled_back: None },
            };
            let this = FwBoot {
                slot: boot.slot,
                version,
                report,
            };
            fw.boots.push(this);
            if !matches!(report, BootReport::RollBackNow { .. }) {
                return Some(this);
            }
            // the image deselected itself and resets: the bootloader runs again
        }
        None
    }

    /// The last power-on.
    pub fn fw_running(&self) -> Option<FwBoot> {
        self.fw.borrow().as_ref()?.boots.last().copied()
    }

    /// Power the device on and hand the station what its platform would: flash, slot, boot
    /// report, identity.
    pub(super) fn fw_parts<N: Net + 'static>(&self) -> Option<UpdateParts<SimPlatform<N>>> {
        let boot = self.fw_power_on()?;
        let guard = self.fw.borrow();
        let fw = guard.as_ref()?;
        Some(UpdateParts {
            flash: SimUpdateFlash(self.fw.clone()),
            buf: Box::new(fwupdate::PageBuf::new()),
            layout: fw.layout,
            slot: boot.slot,
            report: boot.report,
            image: fw.board,
            board: fw.board,
            chip_id: fw.chip_id,
            version: boot.version,
            version_text: Box::leak(boot.version.to_string().into_boxed_str()),
            device_id: [0x24, 0x0A, 0xC4, 0x00, 0x51, 0x4D],
        })
    }
}

/// The flash chip as the updater holds it; the contents stay with the [`World`].
pub struct SimUpdateFlash(Rc<RefCell<Option<FwWorld>>>);

impl SimUpdateFlash {
    fn with<T>(
        &mut self,
        f: impl FnOnce(&mut fwupdate::sim::SimFlash) -> Result<T, SimError>,
    ) -> Result<T, SimError> {
        match self.0.borrow_mut().as_mut() {
            Some(fw) => f(&mut fw.flash),
            None => Err(SimError::Io),
        }
    }
}

impl ErrorType for SimUpdateFlash {
    type Error = SimError;
}

impl ReadNorFlash for SimUpdateFlash {
    const READ_SIZE: usize = 1;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), SimError> {
        self.with(|f| f.read(offset, bytes))
    }

    fn capacity(&self) -> usize {
        self.0.borrow().as_ref().map_or(0, |fw| fw.flash.capacity())
    }
}

impl NorFlash for SimUpdateFlash {
    const WRITE_SIZE: usize = 4;
    const ERASE_SIZE: usize = 4096;

    fn erase(&mut self, from: u32, to: u32) -> Result<(), SimError> {
        self.with(|f| f.erase(from, to))
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), SimError> {
        self.with(|f| f.write(offset, bytes))
    }
}

impl MultiwriteNorFlash for SimUpdateFlash {}
