//! Firmware self-update, the platform's part: the boot check that runs before anything else,
//! and the pieces the update service in `station::update` works with (the flash chip, the
//! page buffer in internal RAM, the identity of this image).
//!
//! `esp-bootloader-esp-idf` is used for the application descriptor only: its `Ota` types
//! rewrite otadata entries with erase + write and know nothing of the trial record that
//! `fwupdate` keeps there (crates/fwupdate/README.md).
use fwupdate::{BootReport, Channel, Layout, PageBuf, Slot, Version};
use station::UpdateParts;

use super::flash::SafeFlash;
use crate::assemble;

/// The running firmware's version (`STATION_FW_VERSION`: the release's `0.3.1` or the
/// candidate's `0.3.1-rc.2` in a CI build, `0.3.1-g1a2b3c4` in a pull request's,
/// `<package version>-dev` in a local one): also what the application descriptor says, which is
/// where `fwpack` takes a package's version from.
pub const FW_VERSION_TEXT: &str = env!("STATION_FW_VERSION");
pub const FW_VERSION: Version = Version::parse_or_panic(FW_VERSION_TEXT);

/// Where updates come from: the project's GitHub Releases (docs/decisions/firmware-updates.md),
/// the latest one or the rolling `rc` by channel (`fwupdate::Channel`). Each image's manifest is
/// the release asset `manifest-<image>.json`; it names its package by the release's
/// versioned download URL (firmware/release.sh).
pub const RELEASES: &str = "https://github.com/exa-pub/microstation/releases";

/// A test image that panics when it is started on trial (`STATION_TEST_CRASH_ON_TRIAL=1`):
/// what the emulator's rollback test installs.
pub const CRASH_ON_TRIAL: bool = matches!(env!("STATION_TEST_CRASH_ON_TRIAL").as_bytes(), b"1");

/// The page buffer of the updater: 4 KiB of internal RAM for the life of the station
/// (`SafeFlash` programs from it with the cache off: not PSRAM, and not a stack).
pub type PageBox = allocator_api2::boxed::Box<PageBuf, esp_alloc::InternalMemory>;

/// What the boot check found.
pub struct Boot {
    pub layout: Layout,
    pub slot: Slot,
    pub report: BootReport,
}

/// Count a trial boot, undo an update that used up its tries, notice an update the
/// bootloader refused. The first statement of `main` after `assemble::early_init()`: one core,
/// no interrupt enabled, no heap, nothing that could fail before it.
///
/// `None`: the flash has no A/B layout (a development partition table): the station then
/// has no self-update.
pub fn boot_check() -> Option<Boot> {
    // SAFETY: nothing else uses the flash yet
    let mut flash = SafeFlash::new(unsafe { esp_hal::peripherals::FLASH::steal() });
    let layout = Layout::from_partition_table(&mut flash).ok()?;
    // the flash page (64 KiB) the bootloader mapped this image from
    let slot = layout.slot_of_address(assemble::image_page())?;
    let report = match fwupdate::boot_check(&mut flash, &layout, slot) {
        // the entry is deselected: the bootloader starts the previous image
        Ok(BootReport::RollBackNow { .. }) => esp_hal::system::software_reset(),
        Ok(report) => report,
        // a flash read error here must not stop the boot
        Err(_) => BootReport::Normal { rolled_back: None },
    };
    Some(Boot {
        layout,
        slot,
        report,
    })
}

impl Boot {
    /// One line for the log, once there is one.
    pub fn log(&self) {
        match self.report {
            BootReport::Trial {
                attempt,
                of,
                version,
                ..
            } => log::info!(
                "boot: slot {}, firmware {version} on trial, boot {attempt} of {of}",
                self.slot.label()
            ),
            BootReport::Normal { rolled_back: None } => log::info!(
                "boot: slot {}, firmware {FW_VERSION_TEXT}",
                self.slot.label()
            ),
            BootReport::Normal {
                rolled_back: Some(rb),
            } => log::warn!(
                "boot: slot {}, firmware {FW_VERSION_TEXT}; update {} {}",
                self.slot.label(),
                rb.version,
                rb.reason.text()
            ),
            BootReport::RollBackNow { .. } => {}
        }
    }

    /// This image cannot run here: if it is on trial, the next reset starts the previous one
    /// (false: it is not on trial).
    #[cfg(shared)]
    pub fn reject(&self) -> bool {
        // SAFETY: as in `boot_check`
        let mut flash = SafeFlash::new(unsafe { esp_hal::peripherals::FLASH::steal() });
        let reason = fwupdate::RejectReason::Unhealthy;
        fwupdate::otadata::reject(&mut flash, &self.layout, self.slot, reason).unwrap_or(false)
    }

    /// What the station's update service needs (allocates the page buffer: call it when the
    /// heap exists).
    pub fn parts<P>(self) -> UpdateParts<P>
    where
        P: station::platform::Platform<UpdateFlash = SafeFlash, PageBuf = PageBox>,
    {
        let mac = esp_hal::efuse::base_mac_address();
        let mut device_id = [0u8; 6];
        device_id.copy_from_slice(mac.as_bytes());
        UpdateParts {
            // SAFETY: as `DataFlash` does: the flash peripheral is shared with the settings
            // store and the filesystem on the same core and executor, in synchronous calls
            flash: SafeFlash::new(unsafe { esp_hal::peripherals::FLASH::steal() }),
            buf: PageBox::new_in(PageBuf::new(), esp_alloc::InternalMemory),
            layout: self.layout,
            slot: self.slot,
            report: self.report,
            image: image(),
            board: assemble::caps().id,
            chip_id: assemble::CHIP_ID,
            version: FW_VERSION,
            version_text: FW_VERSION_TEXT,
            device_id,
        }
    }
}

/// The id of this image, by which it finds its updates: the shared image's name, or the board's id.
#[cfg(shared)]
fn image() -> &'static str {
    env!("STATION_IMAGE")
}
#[cfg(not(shared))]
fn image() -> &'static str {
    assemble::caps().id
}

fn seconds(text: &str) -> Option<u32> {
    text.parse().ok()
}

/// The update source and the timing of the service, from the build's environment.
pub fn config() -> station::UpdateConfig {
    let mut cfg = station::UpdateConfig::default();
    let releases = match env!("STATION_UPDATE_URL") {
        "off" => None,
        "" => Some(RELEASES),
        // tests: a server laid out as GitHub's releases
        url => Some(url),
    };
    if let Some(releases) = releases {
        // this image's manifest per channel (made once, for the life of the station)
        let manifest = |channel: Channel| -> &'static str {
            let mut url = alloc::string::String::new();
            let _ = channel.manifest_url(releases, image(), &mut url);
            alloc::boxed::Box::leak(url.into_boxed_str())
        };
        cfg.url = manifest(Channel::Stable);
        cfg.candidates_url = manifest(Channel::Candidates);
    }
    // tests: the first check this many seconds after boot (default: 2 to 10 minutes)
    if let Some(first) = seconds(env!("STATION_UPDATE_FIRST_S")) {
        cfg.schedule.first_min_s = first;
        cfg.schedule.first_max_s = first;
        cfg.schedule.retry_base_s = cfg.schedule.retry_base_s.min(first.max(5) * 4);
    }
    // tests: a firmware on trial is given up after this many seconds (default: 10 minutes)
    if let Some(deadline) = seconds(env!("STATION_UPDATE_HEALTH_S")) {
        cfg.health.deadline_s = deadline;
    }
    cfg
}
