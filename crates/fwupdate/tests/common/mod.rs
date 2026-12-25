//! A simulated station for the integration tests: flash with a power supply that can fail, the
//! bootloader model, a static web host, and a "firmware" that behaves the way the integration
//! guide prescribes (boot check first, then the updater, then the update service).
#![allow(dead_code)]

use std::collections::HashMap;

use embedded_io_async::{ErrorKind, ErrorType, Read};
use fwupdate::image::{self, CHIP_ESP32};
use fwupdate::otadata::OtaData;
use fwupdate::sim::{self, Power, SimFlash, SimStore, Tear, block_on};
use fwupdate::{
    Approved, BoardId, BootReport, Config, HealthConfig, HealthMonitor, HttpClient, Identity,
    Layout, Level, NoPacing, Origin, PageBuf, Phase, Region, RejectReason, Response, Slot,
    UpdateError, Updater, Verdict, Version, boot_check,
};

pub const CHIP: u16 = CHIP_ESP32;
pub const BOARD: &str = "core2-v13";
pub const SLOT_LEN: u32 = 0x10000;
pub const LAYOUT: Layout = Layout {
    otadata: 0xF000,
    slots: [
        Region {
            offset: 0x20000,
            len: SLOT_LEN,
        },
        Region {
            offset: 0x30000,
            len: SLOT_LEN,
        },
    ],
};
pub const FLASH_LEN: usize = 0x40000;
pub const MANIFEST_URL: &str = "https://microstation.example/fw/core2-v13/manifest.json";

pub fn v(major: u8, minor: u8, patch: u16) -> Version {
    Version::new(major, minor, patch)
}

pub fn identity(running: Version) -> Identity {
    Identity {
        board: BoardId::new(BOARD).unwrap(),
        chip_id: CHIP,
        running,
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The transfer broke.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Broken;

impl std::fmt::Display for Broken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("connection broke")
    }
}

impl std::error::Error for Broken {}

impl embedded_io_async::Error for Broken {
    fn kind(&self) -> ErrorKind {
        ErrorKind::ConnectionReset
    }
}

/// A static web host: files by URL, optional range support, connections that break.
#[derive(Default)]
pub struct Site {
    pub files: HashMap<String, Vec<u8>>,
    /// The server ignores `Range` and always sends the whole file.
    pub no_ranges: bool,
    /// Every connection breaks after this many body bytes (`None`: never).
    pub break_after: Option<usize>,
    /// A broken connection looks like a clean end of the body instead of an error.
    pub break_silently: bool,
    /// The host is unreachable.
    pub down: bool,
    /// (url, from) of every request.
    pub requests: Vec<(String, u64)>,
    /// Body bytes handed out in total.
    pub served: usize,
}

impl Site {
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish packages (version, image) with a manifest that lists them.
    pub fn publish(&mut self, releases: &[(Version, &[u8])]) {
        self.publish_with(releases, |_| String::new());
    }

    /// The same, with extra manifest fields per release (`,"rollout":0`).
    pub fn publish_with(
        &mut self,
        releases: &[(Version, &[u8])],
        extra: impl Fn(Version) -> String,
    ) {
        let mut entries = Vec::new();
        for (version, image) in releases {
            let pkg = sim::package(BOARD, *version, Version::NONE, image);
            let name = format!("{BOARD}-{version}.gbfw");
            let header = fwupdate::Header::parse(&pkg).unwrap();
            entries.push(format!(
                r#"{{"image":"{BOARD}","boards":["other","{BOARD}"],"version":"{version}","url":"{name}","size":{},"sha256":"{}"{}}}"#,
                pkg.len(),
                hex(&header.sha256),
                extra(*version)
            ));
            self.files.insert(
                format!("https://microstation.example/fw/core2-v13/{name}"),
                pkg,
            );
        }
        let manifest = format!(
            r#"{{"format":1,"releases":[{}]}}"#,
            entries.join(",")
        );
        self.files
            .insert(MANIFEST_URL.to_string(), manifest.into_bytes());
    }
}

pub struct Body<'a> {
    data: &'a [u8],
    budget: Option<usize>,
    silent: bool,
    served: &'a mut usize,
}

impl ErrorType for Body<'_> {
    type Error = Broken;
}

impl Read for Body<'_> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Broken> {
        // like a TCP stream: at most a segment at a time
        let mut n = buf.len().min(self.data.len()).min(1460);
        if let Some(budget) = self.budget.as_mut() {
            if *budget == 0 && !self.data.is_empty() {
                return if self.silent { Ok(0) } else { Err(Broken) };
            }
            n = n.min(*budget);
            *budget -= n;
        }
        buf[..n].copy_from_slice(&self.data[..n]);
        self.data = &self.data[n..];
        *self.served += n;
        Ok(n)
    }
}

impl HttpClient for Site {
    type Error = Broken;
    type Body<'a> = Body<'a>;

    async fn get<'a>(&'a mut self, url: &str, from: u64) -> Result<Response<Body<'a>>, Broken> {
        self.requests.push((url.to_string(), from));
        if self.down {
            return Err(Broken);
        }
        let Some(file) = self.files.get(url) else {
            return Ok(Response {
                status: 404,
                offset: 0,
                body: Body {
                    data: b"not found",
                    budget: None,
                    silent: false,
                    served: &mut self.served,
                },
            });
        };
        let (status, offset) = if from > 0 && !self.no_ranges {
            if from as usize >= file.len() {
                return Ok(Response {
                    status: 416,
                    offset: 0,
                    body: Body {
                        data: b"",
                        budget: None,
                        silent: false,
                        served: &mut self.served,
                    },
                });
            }
            (206, from)
        } else {
            (200, 0)
        };
        Ok(Response {
            status,
            offset,
            body: Body {
                data: &file[offset as usize..],
                budget: self.break_after,
                silent: self.break_silently,
                served: &mut self.served,
            },
        })
    }
}

/// How a firmware version behaves once it runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Behaviour {
    /// Comes up, reaches the backend, confirms.
    Good,
    /// Resets before it gets as far as confirming (after the boot check).
    Crashes,
    /// Comes up but never gets a network: rejects itself at the deadline.
    NoNetwork,
    /// Does not hold this board: gives itself up right after the boot check
    /// (firmware/src/noboard.rs).
    NoBoard,
}

/// What one power-on of the station led to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    /// The power failed (the supply is dead; restore it and boot again).
    PowerLost,
    /// The firmware asked for a reset (rollback, crash, or a staged update was applied).
    Reset,
    /// The station is up and has nothing more to do.
    Settled,
}

/// One boot as the bootloader and the firmware saw it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BootLog {
    pub slot: Slot,
    pub version: Version,
    pub report: Option<BootReport>,
}

pub struct Station {
    pub flash: SimFlash,
    pub store: SimStore,
    pub power: Power,
    /// Every firmware image this world knows, to tell which one a slot holds.
    pub images: Vec<(Version, Vec<u8>, Behaviour)>,
    pub boots: Vec<BootLog>,
    pub device_id: Vec<u8>,
    pub checkpoint: u32,
    /// What the last settled boot's update check ended with.
    pub last_error: Option<UpdateError>,
}

impl Station {
    /// A factory-fresh station: `first` in `ota_0`, blank otadata, blank second slot.
    pub fn new(first: Version) -> Self {
        let power = Power::new();
        let mut st = Station {
            flash: SimFlash::with_power(FLASH_LEN, power.clone()),
            store: SimStore::new(power.clone()),
            power,
            images: Vec::new(),
            boots: Vec::new(),
            device_id: b"02:00:00:4d:35:01".to_vec(),
            checkpoint: 8192,
            last_error: None,
        };
        let img = st.add_image(first, Behaviour::Good);
        st.flash.load(LAYOUT.slots[0].offset, &img);
        st
    }

    /// Make a firmware image for `version` known to this world; returns its bytes.
    pub fn add_image(&mut self, version: Version, behaviour: Behaviour) -> Vec<u8> {
        let img = sim::test_image_versioned(
            CHIP,
            version.numbers() as u64,
            20_000 + (version.numbers() as usize % 7) * 4096,
            &version.to_string(),
        );
        self.images.push((version, img.clone(), behaviour));
        img
    }

    pub fn image(&self, version: Version) -> &[u8] {
        &self
            .images
            .iter()
            .find(|(ver, _, _)| *ver == version)
            .unwrap()
            .1
    }

    /// Which known firmware is in `slot`, complete and intact.
    pub fn version_in(&self, slot: Slot) -> Option<(Version, Behaviour)> {
        let region = LAYOUT.slot(slot);
        self.images.iter().find_map(|(version, img, behaviour)| {
            (self.flash.peek(region.offset, img.len()) == &img[..])
                .then_some((*version, *behaviour))
        })
    }

    pub fn otadata(&mut self) -> OtaData {
        OtaData::read(&mut self.flash, &LAYOUT).unwrap()
    }

    pub fn config(&self, running: Version) -> Config {
        Config {
            checkpoint: self.checkpoint,
            ..Config::new(identity(running))
        }
    }

    /// Power on: bootloader, boot check, updater, health decision, one round of the update
    /// service. Panics if the device does not boot a complete known image.
    pub fn boot(&mut self, site: &mut Site) -> Outcome {
        if self.power.is_dead() {
            self.power.restore();
        }
        let boot = sim::bootloader(&mut self.flash, &LAYOUT, CHIP)
            .unwrap_or_else(|| panic!("BRICKED: no bootable image. otadata {:?}", self.otadata()));
        let slot = boot.slot;
        let (version, behaviour) = self
            .version_in(slot)
            .expect("the bootloader started an image nobody built");
        self.boots.push(BootLog {
            slot,
            version,
            report: None,
        });
        // --- first statement of main
        let report = match boot_check(&mut self.flash, &LAYOUT, slot) {
            Ok(r) => r,
            Err(_) if self.power.is_dead() => return Outcome::PowerLost,
            Err(e) => panic!("boot check failed with power on: {e}"),
        };
        self.boots.last_mut().unwrap().report = Some(report);
        if let BootReport::Trial { .. } = report {
            // while an image is on trial the other slot is its way back
            assert!(
                self.version_in(slot.other()).is_some(),
                "on trial without an intact previous image"
            );
        }
        if matches!(report, BootReport::RollBackNow { .. }) {
            return Outcome::Reset;
        }
        if matches!(report, BootReport::Trial { .. }) && behaviour == Behaviour::Crashes {
            return Outcome::Reset;
        }
        if matches!(report, BootReport::Trial { .. }) && behaviour == Behaviour::NoBoard {
            let reason = RejectReason::WrongBoard;
            assert!(fwupdate::otadata::reject(&mut self.flash, &LAYOUT, slot, reason).unwrap());
            return Outcome::Reset;
        }
        // --- the station comes up
        let cfg = self.config(version);
        let device_id = self.device_id.clone();
        let result = block_on(async {
            let mut buf = PageBuf::new();
            let mut up = Updater::open(
                &mut self.flash,
                self.store.clone(),
                LAYOUT,
                cfg,
                slot,
                report,
            )
            .await;
            if let Some(trial) = up.trial() {
                let mut health = HealthMonitor::new(trial.expect, HealthConfig::default());
                health.reached(Level::Ui);
                if behaviour == Behaviour::Good {
                    health.reached(Level::Wifi);
                    health.reached(Level::Backend);
                }
                match health.poll(600) {
                    Verdict::Confirm => up.confirm().await?,
                    Verdict::Reject => {
                        assert!(up.reject(RejectReason::Unhealthy).await?);
                        return Ok(Outcome::Reset);
                    }
                    Verdict::Wait => unreachable!(),
                }
            }
            // --- the periodic check
            if up.staged().is_none() {
                match up
                    .check(site, MANIFEST_URL, Origin::Auto, &device_id, &mut buf)
                    .await?
                {
                    Some(offer) => {
                        up.download(site, &offer.release, Origin::Auto, &mut buf, &mut NoPacing)
                            .await?
                    }
                    None => return Ok(Outcome::Settled),
                }
            }
            // --- idle: switch and restart
            up.apply(Level::Backend, &mut buf, &mut NoPacing).await?;
            Ok(Outcome::Reset)
        });
        match result {
            _ if self.power.is_dead() => Outcome::PowerLost,
            Ok(outcome) => {
                self.last_error = None;
                outcome
            }
            Err(e) => {
                // a failed check or download: the station stays up and tries later
                self.last_error = Some(e);
                Outcome::Settled
            }
        }
    }

    /// Boot again and again until the station settles (or `max` boots are used up).
    pub fn run(&mut self, site: &mut Site, max: usize) -> Outcome {
        for _ in 0..max {
            match self.boot(site) {
                Outcome::Settled => return Outcome::Settled,
                Outcome::PowerLost | Outcome::Reset => {}
            }
        }
        panic!(
            "no stable state after {max} boots: {:?}",
            &self.boots[self.boots.len().saturating_sub(8)..]
        );
    }

    /// Like [`Station::run`], but a check or download that failed is tried again (the
    /// station's next periodic check) until one boot ends without an error.
    pub fn run_through(&mut self, site: &mut Site, max: usize) -> Outcome {
        for _ in 0..max {
            if self.boot(site) == Outcome::Settled && self.last_error.is_none() {
                return Outcome::Settled;
            }
        }
        panic!(
            "no stable state after {max} boots ({:?}): {:?}",
            self.last_error,
            &self.boots[self.boots.len().saturating_sub(8)..]
        );
    }

    pub fn running(&self) -> BootLog {
        *self.boots.last().unwrap()
    }

    /// The firmware the bootloader would start right now.
    pub fn version_in_running(&mut self) -> Option<Version> {
        let mut probe = SimFlash::new(FLASH_LEN);
        probe.load(0, self.flash.contents());
        let boot = sim::bootloader(&mut probe, &LAYOUT, CHIP)?;
        self.version_in(boot.slot).map(|(version, _)| version)
    }

    pub fn running_or_none(&self) -> Option<BootLog> {
        self.boots.last().copied()
    }

    pub fn state(&self) -> fwupdate::State {
        self.store
            .record()
            .and_then(|r| fwupdate::State::decode(&r))
            .unwrap_or_default()
    }

    /// The checks every finished scenario must pass.
    pub fn assert_settled_on(&mut self, version: Version) {
        let last = self.running();
        assert_eq!(last.version, version, "boots: {:?}", self.boots);
        assert_eq!(self.flash.stats.violations, 0, "NOR rule broken");
        assert!(
            self.flash.stats.max_sectors_per_erase <= 1,
            "an erase call covered more than one sector"
        );
        assert!(self.flash.stats.max_bytes_per_program <= 4096);
        let data = self.otadata();
        assert_eq!(data.selected(), Some(last.slot), "{data:?}");
        let entry = data.entries[data.active().unwrap()];
        assert!(
            entry.trial().is_none_or(|t| t.confirmed),
            "settled while on trial: {entry:?}"
        );
        assert_eq!(self.state().phase, Phase::Idle);
        assert!(
            image::validate(
                self.flash
                    .peek(LAYOUT.slot(last.slot).offset, SLOT_LEN as usize)
            )
            .is_ok()
        );
    }
}

/// All the ways an operation can be torn that the sweeps try.
pub fn tears() -> [Tear; 10] {
    [
        Tear::Before,
        Tear::Partial(1),
        Tear::Partial(2),
        Tear::Partial(0x5EED),
        Tear::Partial(0xFFFF_0000_1234),
        Tear::Partial(77),
        Tear::Partial(4099),
        Tear::Partial(123_456_789),
        Tear::Partial(0xDEAD_BEEF_0BAD_F00D),
        Tear::After,
    ]
}

/// Install from a byte slice as the owner (no question asked).
pub fn install_file(
    up: &mut Updater<&mut SimFlash, SimStore>,
    package: &[u8],
    origin: Origin,
) -> Result<fwupdate::Header, UpdateError> {
    let mut buf = PageBuf::new();
    let mut reader = package;
    block_on(up.install(&mut reader, origin, &mut Approved, &mut buf, &mut NoPacing))
}
