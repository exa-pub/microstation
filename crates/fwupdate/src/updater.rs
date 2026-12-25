//! The updater: one object that owns the flash handle and the state record and takes a
//! station through check → download → verify → stage → activate → trial → confirm / reject.
//! Every method leaves flash and record in a state from which a reboot at any instant
//! recovers (the fault-injection tests cut the power at every flash operation and record
//! store).

use embedded_io_async::Read;
use embedded_storage::nor_flash::MultiwriteNorFlash;

use crate::health::Level;
use crate::install::{PAGE, Pacer, PageBuf, hash_region, read_full, write_page};
use crate::manifest::{Chooser, ManifestError, Reader, Release, Url};
use crate::otadata::{self, BootReport, RejectReason, Rollback, SlotError, TrialParams};
use crate::package::{
    BoardId, HEADER_LEN, Header, HeaderError, Holds, Identity, Origin, Refusal, Relation,
};
use crate::partition::{Layout, Slot};
use crate::state::{Failed, Phase, STATE_LEN, State, StateStore, Target};
use crate::{Version, image};

/// The answer to an HTTP GET.
pub struct Response<B> {
    /// The status code (200, 206, 404, ...).
    pub status: u16,
    /// Position of the body's first byte in the resource: 0 for a 200, the start of
    /// `Content-Range` for a 206.
    pub offset: u64,
    pub body: B,
}

/// The one thing the updater needs from the station's HTTP facility. Static hosting is
/// enough on the other side: plain GET, optionally with a range.
pub trait HttpClient {
    type Error: core::fmt::Debug;
    type Body<'a>: Read
    where
        Self: 'a;

    /// GET `url` (`https://` with certificate checking, or `http://`), following redirects.
    /// With `from > 0` send `Range: bytes={from}-`. A server that ignores the range answers
    /// 200 with the whole resource; that is fine (`offset` 0, the updater skips).
    /// The body ends (`read` returns 0) at the end of the response; a connection that breaks
    /// earlier must be an error or simply end — both lead to a resumed download later.
    async fn get<'a>(
        &'a mut self,
        url: &str,
        from: u64,
    ) -> Result<Response<Self::Body<'a>>, Self::Error>;
}

/// What the owner is asked before a package that did not come from the automatic source is
/// installed.
#[derive(Clone, Copy, Debug)]
pub struct InstallRequest {
    pub origin: Origin,
    pub version: Version,
    pub running: Version,
    pub relation: Relation,
    /// The package's build tag (NUL padded ASCII).
    pub build: [u8; 32],
    pub image_len: u32,
}

/// The on-device confirmation of an installation the bot asked for
/// ("Install firmware 1.5.0 from the bot?"). The station implements it with a dialog, or
/// answers `true` at once when the owner has set "Bot access: Always". Called after the
/// package header has been checked and before anything is erased; only for [`Origin::Bot`].
pub trait ConfirmInstall {
    async fn confirm_install(&mut self, request: &InstallRequest) -> bool;
}

/// Answers every request with yes (for callers that have asked already).
pub struct Approved;

impl ConfirmInstall for Approved {
    async fn confirm_install(&mut self, _request: &InstallRequest) -> bool {
        true
    }
}

/// Why an updater operation did not complete. Everything except `Flash`/`Slot` leaves the
/// station exactly as it was, or with a partial download that a later attempt resumes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UpdateError {
    /// The transfer failed (connection, TLS, read error): try again later.
    Transfer,
    /// The server answered with this status.
    HttpStatus(u16),
    Manifest(ManifestError),
    Header(HeaderError),
    Refused(Refusal),
    /// The package is not the one the manifest announced (image, version, length or hash differ).
    NotAsAnnounced,
    /// The source ended before the image did. A download resumes from where it stopped.
    Truncated,
    /// The image in the slot does not have the announced SHA-256 (damaged in transfer or in
    /// flash). The slot is left unselected.
    HashMismatch,
    /// A flash operation on the application slot failed.
    Flash,
    Slot(SlotError),
    /// The state record could not be written.
    Store,
    /// The owner said no.
    Declined,
    /// Nothing is staged.
    NothingStaged,
    /// The running image is itself on trial: the other slot is its way back and is not
    /// touched until the trial is over.
    OnTrial,
}

impl core::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            UpdateError::Transfer => f.write_str("transfer failed"),
            UpdateError::HttpStatus(s) => write!(f, "update server answered {s}"),
            UpdateError::Manifest(e) => e.fmt(f),
            UpdateError::Header(e) => e.fmt(f),
            UpdateError::Refused(e) => e.fmt(f),
            UpdateError::NotAsAnnounced => {
                f.write_str("package is not the one the update source announced")
            }
            UpdateError::Truncated => f.write_str("package is incomplete"),
            UpdateError::HashMismatch => {
                f.write_str("firmware image is damaged (SHA-256 does not match)")
            }
            UpdateError::Flash => f.write_str("flash write failed"),
            UpdateError::Slot(e) => e.fmt(f),
            UpdateError::Store => f.write_str("cannot save the update state"),
            UpdateError::Declined => f.write_str("installation was declined on the device"),
            UpdateError::NothingStaged => f.write_str("no update is ready to install"),
            UpdateError::OnTrial => {
                f.write_str("the running firmware is still being verified; try again later")
            }
        }
    }
}

impl From<SlotError> for UpdateError {
    fn from(e: SlotError) -> Self {
        UpdateError::Slot(e)
    }
}

/// Fixed parameters of the updater.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub me: Identity,
    /// Boots a new image gets to confirm itself before it is undone.
    pub max_tries: u8,
    /// The download position is saved every this many bytes (a multiple of 4096): what a
    /// power cut can cost in repeated transfer.
    pub checkpoint: u32,
    /// How often the automatic check may retry an image that ran but did not prove healthy
    /// (no network after the update, typically). Images that crashed are never retried
    /// automatically.
    pub unhealthy_retries: u8,
}

impl Config {
    pub const fn new(me: Identity) -> Self {
        Config {
            me,
            max_tries: 3,
            checkpoint: 64 * 1024,
            unhealthy_retries: 2,
        }
    }
}

/// The running image's trial, if it is on one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TrialInfo {
    pub attempt: u8,
    pub of: u8,
    /// The health level to reach ([`crate::HealthMonitor::new`]).
    pub expect: u8,
}

/// A release the update source offers this station.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Offer {
    /// With `url` resolved against the manifest's URL.
    pub release: Release,
    pub relation: Relation,
}

/// A snapshot for the UI, the shell and `/proc/fwupdate`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Progress {
    pub running: Version,
    pub slot: Slot,
    pub trial: Option<TrialInfo>,
    pub phase: Phase,
    pub target: Option<Version>,
    pub written: u32,
    pub total: u32,
    pub failed: Option<Failed>,
}

/// The updater. `F`: the flash chip (absolute offsets; `embedded-storage` NOR traits, with
/// programs that may clear further bits of a programmed word). `S`: the state record.
pub struct Updater<F, S> {
    flash: F,
    store: S,
    layout: Layout,
    cfg: Config,
    slot: Slot,
    state: State,
    trial: Option<TrialInfo>,
    /// The staged image was hashed in flash during this boot.
    verified: bool,
    /// Image bytes programmed so far in the running transfer, and since the last checkpoint.
    pos: u32,
    unsaved: u32,
    /// An update was found undone at this boot.
    rolled_back: bool,
}

impl<F: MultiwriteNorFlash, S: StateStore> Updater<F, S> {
    /// Start the updater after [`crate::boot_check`]: loads the record and brings it in line
    /// with what the boot check found (records a rollback, notes a trial, forgets a download
    /// that cannot be resumed).
    ///
    /// `slot`: the slot the firmware runs from. `boot`: the report of this boot's
    /// [`crate::boot_check`] (which must have been acted on: after `RollBackNow` the
    /// firmware resets instead of coming here).
    pub async fn open(
        flash: F,
        mut store: S,
        layout: Layout,
        cfg: Config,
        slot: Slot,
        boot: BootReport,
    ) -> Self {
        let mut buf = [0u8; STATE_LEN];
        let loaded = match store.load(&mut buf).await {
            Ok(true) => State::decode(&buf),
            Ok(false) => None,
            Err(e) => {
                log::warn!("fwupdate: state record unreadable: {e:?}");
                None
            }
        };
        let mut u = Updater {
            flash,
            store,
            layout,
            cfg,
            slot,
            state: loaded.unwrap_or_default(),
            trial: None,
            verified: false,
            pos: 0,
            unsaved: 0,
            rolled_back: false,
        };
        let before = u.state;
        match boot {
            BootReport::Trial {
                attempt,
                of,
                expect,
                version,
            } => {
                log::info!("fwupdate: firmware {version} on trial, boot {attempt} of {of}");
                u.trial = Some(TrialInfo {
                    attempt,
                    of,
                    expect,
                });
                // a download towards the fallback slot is not continued during a trial
                u.state.phase = match u.state.target {
                    Some(_) => Phase::Activated,
                    None => Phase::Idle,
                };
            }
            BootReport::Normal { rolled_back } => {
                if let Some(rb) = rolled_back {
                    u.record_rollback(rb);
                    u.rolled_back = true;
                }
                match (u.state.phase, u.state.target.map(|t| t.origin)) {
                    // the switch happened and was settled, or never took effect
                    (Phase::Activated, _) => u.forget_target(),
                    // only a download from the update source can be picked up again
                    (Phase::Downloading, Some(Origin::Owner | Origin::Bot)) => u.forget_target(),
                    _ => {}
                }
            }
            BootReport::RollBackNow { .. } => {}
        }
        if u.state != before || loaded.is_none() {
            let _ = u.save().await;
        }
        if matches!(
            boot,
            BootReport::Normal {
                rolled_back: Some(_)
            }
        ) {
            // only after the record has it
            if let Err(e) = otadata::mark_reported(&mut u.flash, &u.layout) {
                log::warn!("fwupdate: {e}");
            }
        }
        u
    }

    fn record_rollback(&mut self, rb: Rollback) {
        log::warn!(
            "fwupdate: firmware {} {}; back on {}",
            rb.version,
            rb.reason.text(),
            self.cfg.me.running
        );
        let sha8 = match self.state.target {
            Some(t) if t.version == rb.version => first8(&t.sha256),
            _ => [0; 8],
        };
        let count = match self.state.failed {
            Some(f) if f.sha8 == sha8 && f.version == rb.version => f.count.saturating_add(1),
            _ => 1,
        };
        self.state.failed = Some(Failed {
            version: rb.version,
            sha8,
            reason: rb.reason,
            count,
        });
        self.forget_target();
    }

    fn forget_target(&mut self) {
        self.state.phase = Phase::Idle;
        self.state.target = None;
        self.state.written = 0;
        self.verified = false;
    }

    async fn save(&mut self) -> Result<(), UpdateError> {
        self.store.store(&self.state.encode()).await.map_err(|e| {
            log::warn!("fwupdate: cannot save state: {e:?}");
            UpdateError::Store
        })
    }

    fn other(&self) -> crate::partition::Region {
        self.layout.slot(self.slot.other())
    }

    /// The running image's trial, if it is on one: feed a [`crate::HealthMonitor`] and call
    /// [`Updater::confirm`] or [`Updater::reject`].
    pub fn trial(&self) -> Option<TrialInfo> {
        self.trial
    }

    /// The update that was found undone at this boot (to tell the owner once).
    pub fn rolled_back(&self) -> Option<Failed> {
        self.state.failed.filter(|_| self.rolled_back)
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    /// A snapshot for display.
    pub fn progress(&self) -> Progress {
        Progress {
            running: self.cfg.me.running,
            slot: self.slot,
            trial: self.trial,
            phase: self.state.phase,
            target: self.state.target.map(|t| t.version),
            written: self.state.written,
            total: self.state.target.map_or(0, |t| t.image_len),
            failed: self.state.failed,
        }
    }

    /// The staged version, ready for [`Updater::apply`].
    pub fn staged(&self) -> Option<Version> {
        match (self.state.phase, self.state.target) {
            (Phase::Staged, Some(t)) => Some(t.version),
            _ => None,
        }
    }

    /// The image the automatic check must not fetch again: by hash, or by version when the
    /// hash is not known (the record was lost between the switch and the rollback).
    fn blocked(&self) -> (Option<[u8; 8]>, Option<Version>) {
        match self.state.failed {
            Some(f)
                if f.reason != RejectReason::Unhealthy || f.count > self.cfg.unhealthy_retries =>
            {
                if f.sha8 != [0; 8] {
                    (Some(f.sha8), None)
                } else {
                    (None, Some(f.version))
                }
            }
            _ => (None, None),
        }
    }

    /// Fetch the manifest at `url` and choose the release for this board.
    ///
    /// [`Origin::Auto`] offers only what the periodic check may install by itself (newer,
    /// inside the rollout, not the image that just failed). [`Origin::Owner`] ("Check now")
    /// offers the newest installable release whatever its relation to the running version.
    /// The manifest is read through `buf`, whatever its length. `device_id`: any stable bytes of this
    /// station (MAC address), for the staged rollout.
    pub async fn check<H: HttpClient>(
        &mut self,
        http: &mut H,
        url: &str,
        origin: Origin,
        device_id: &[u8],
        buf: &mut PageBuf,
    ) -> Result<Option<Offer>, UpdateError> {
        let mut resp = http.get(url, 0).await.map_err(transfer)?;
        if resp.status != 200 {
            return Err(UpdateError::HttpStatus(resp.status));
        }
        let (skip_sha8, skip_version) = self.blocked();
        let mut manifest = Reader::new(Chooser {
            me: &self.cfg.me,
            origin,
            device_id,
            skip_sha8,
            skip_version,
        });
        loop {
            let n = read_full(&mut resp.body, &mut buf.0)
                .await
                .map_err(transfer)?;
            manifest
                .feed(&buf.0[..n])
                .map_err(UpdateError::Manifest)?;
            if n < PAGE {
                break;
            }
        }
        let Some(mut release) = manifest.finish().map_err(UpdateError::Manifest)? else {
            return Ok(None);
        };
        release.url = Url::resolve(url, release.url.as_str())
            .ok_or(UpdateError::Manifest(ManifestError::UrlTooLong))?;
        Ok(Some(Offer {
            release,
            relation: Relation::of(release.version, self.cfg.me.running),
        }))
    }

    /// Download the offered release into the other slot and verify it there. Returns when
    /// the image is staged. A download that was interrupted (connection lost, power cut,
    /// reboot) continues where its last checkpoint was when the same release is offered
    /// again; a different release starts over.
    ///
    /// RAM: `buf` only. Flash: one sector erased and programmed per 4 KiB received, the
    /// pacer in between.
    pub async fn download<H: HttpClient, P: Pacer>(
        &mut self,
        http: &mut H,
        release: &Release,
        origin: Origin,
        buf: &mut PageBuf,
        pacer: &mut P,
    ) -> Result<(), UpdateError> {
        if self.trial.is_some() {
            return Err(UpdateError::OnTrial);
        }
        let same = |t: &Target| t.sha256 == release.sha256 && t.version == release.version;
        let from = match (self.state.phase, self.state.target) {
            (Phase::Staged, Some(t)) if same(&t) => return Ok(()),
            (Phase::Downloading, Some(t)) if same(&t) && self.state.written > 0 => {
                log::info!(
                    "fwupdate: resuming {} at {} of {}",
                    t.version,
                    self.state.written,
                    t.image_len
                );
                t.data_offset as u64 + self.state.written as u64
            }
            _ => 0,
        };
        let mut resp = http
            .get(release.url.as_str(), from)
            .await
            .map_err(transfer)?;
        if !matches!(resp.status, 200 | 206) {
            return Err(UpdateError::HttpStatus(resp.status));
        }
        if resp.offset > from {
            return Err(UpdateError::Transfer);
        }
        if from > 0 {
            // (a server without range support sent the whole file: skip what is there)
            skip_bytes(&mut resp.body, from - resp.offset, buf).await?;
            self.pos = self.state.written;
            self.unsaved = 0;
        } else {
            let (header, holds) = read_header(&mut resp.body, &self.cfg.me.board, buf).await?;
            if header.image != release.image
                || header.version != release.version
                || header.sha256 != release.sha256
                || header.package_len() != release.size as u64
            {
                return Err(UpdateError::NotAsAnnounced);
            }
            header
                .check_board(holds, Some(&release.image), &self.cfg.me)
                .map_err(UpdateError::Refused)?;
            self.begin(&header, origin).await?;
        }
        self.write_body(&mut resp.body, buf, pacer).await
    }

    /// Install a package from a byte stream that starts at the package's first byte (a file
    /// the bot uploaded, an SD card). Any version for this board is accepted
    /// ([`Origin::Owner`], [`Origin::Bot`]); for [`Origin::Bot`] the owner is asked through
    /// `confirm` first. Returns the package's header when the image is staged; nothing is
    /// selected for boot until [`Updater::apply`].
    pub async fn install<R: Read, C: ConfirmInstall, P: Pacer>(
        &mut self,
        package: &mut R,
        origin: Origin,
        confirm: &mut C,
        buf: &mut PageBuf,
        pacer: &mut P,
    ) -> Result<Header, UpdateError> {
        if self.trial.is_some() {
            return Err(UpdateError::OnTrial);
        }
        let (header, holds) = read_header(package, &self.cfg.me.board, buf).await?;
        header
            .check_board(holds, None, &self.cfg.me)
            .and_then(|()| header.check(&self.cfg.me, self.other().len, origin))
            .map_err(UpdateError::Refused)?;
        if origin == Origin::Bot {
            let request = InstallRequest {
                origin,
                version: header.version,
                running: self.cfg.me.running,
                relation: Relation::of(header.version, self.cfg.me.running),
                build: header.build,
                image_len: header.image_len,
            };
            if !confirm.confirm_install(&request).await {
                return Err(UpdateError::Declined);
            }
        }
        self.begin(&header, origin).await?;
        self.write_body(package, buf, pacer).await?;
        Ok(header)
    }

    /// Accept `header` as the new target: from here on the other slot is being rewritten.
    async fn begin(&mut self, header: &Header, origin: Origin) -> Result<(), UpdateError> {
        header
            .check(&self.cfg.me, self.other().len, origin)
            .map_err(UpdateError::Refused)?;
        // the slot about to be erased must not be the one a reset would start
        otadata::settle(&mut self.flash, &self.layout, self.slot)?;
        self.state.phase = Phase::Downloading;
        self.state.written = 0;
        self.pos = 0;
        self.unsaved = 0;
        self.state.target = Some(Target {
            version: header.version,
            image_len: header.image_len,
            sha256: header.sha256,
            data_offset: header.data_offset(),
            origin,
        });
        self.verified = false;
        self.save().await
    }

    /// Write image bytes from `body` (positioned at image offset `self.pos`) until the image
    /// is complete, then verify and stage it. Only the reading depends on the kind of
    /// stream; everything else is in [`Self::put_page`] and [`Self::finish`].
    async fn write_body<R: Read, P: Pacer>(
        &mut self,
        body: &mut R,
        buf: &mut PageBuf,
        pacer: &mut P,
    ) -> Result<(), UpdateError> {
        loop {
            let want = self.want();
            if want == 0 {
                return self.finish(buf, pacer).await;
            }
            let got = read_full(body, &mut buf.0[..want])
                .await
                .map_err(transfer)?;
            self.put_page(buf, got, pacer).await?;
        }
    }

    /// Bytes of the next page (0: the image is complete).
    fn want(&self) -> usize {
        let total = self.state.target.map_or(0, |t| t.image_len);
        total.saturating_sub(self.pos).min(PAGE as u32) as usize
    }

    /// Program the next page (`got` bytes were read for it) and save a checkpoint when due.
    async fn put_page<P: Pacer>(
        &mut self,
        buf: &mut PageBuf,
        got: usize,
        pacer: &mut P,
    ) -> Result<(), UpdateError> {
        let want = self.want();
        let total = self.state.target.map_or(0, |t| t.image_len);
        if got < want {
            // what was programmed since the last checkpoint is written again on resume
            return Err(UpdateError::Truncated);
        }
        if self.pos == 0 {
            // the first page: is this an image for this chip, and the version it says it is?
            let head = &buf.0[..want];
            let refusal = if !image::head_is_for_chip(head, self.cfg.me.chip_id) {
                Some(Refusal::WrongChip)
            } else {
                image::app_desc_version(head)
                    .and_then(Version::parse)
                    .filter(|v| self.state.target.is_some_and(|t| t.version != *v))
                    .map(Refusal::Mislabelled)
            };
            if let Some(refusal) = refusal {
                self.forget_target();
                self.save().await?;
                return Err(UpdateError::Refused(refusal));
            }
        }
        let region = self.other();
        write_page(&mut self.flash, region, self.pos, buf, want, total, pacer)
            .await
            .map_err(|_| UpdateError::Flash)?;
        self.pos += want as u32;
        self.unsaved += want as u32;
        if self.unsaved >= self.cfg.checkpoint.max(PAGE as u32) && self.pos < total {
            self.state.written = self.pos;
            self.unsaved = 0;
            self.save().await?;
        }
        Ok(())
    }

    /// The image is all there: hash it in flash and stage it.
    async fn finish<P: Pacer>(
        &mut self,
        buf: &mut PageBuf,
        pacer: &mut P,
    ) -> Result<(), UpdateError> {
        let Some(target) = self.state.target else {
            return Err(UpdateError::NothingStaged);
        };
        self.state.written = target.image_len;
        let region = self.other();
        let hash = hash_region(&mut self.flash, region, target.image_len, buf, pacer)
            .await
            .map_err(|_| UpdateError::Flash)?;
        if hash != target.sha256 {
            log::warn!(
                "fwupdate: image {} in {} does not match its SHA-256",
                target.version,
                self.slot.other().label()
            );
            self.forget_target();
            self.save().await?;
            return Err(UpdateError::HashMismatch);
        }
        self.state.phase = Phase::Staged;
        self.verified = true;
        self.save().await?;
        log::info!(
            "fwupdate: {} staged in {}",
            target.version,
            self.slot.other().label()
        );
        Ok(())
    }

    /// Select the staged image for the next boot, on trial. The caller resets the station
    /// afterwards, when it is idle. `expect`: how far the station is up *now* (the new image
    /// must get as far to be confirmed, see [`crate::HealthMonitor`]).
    ///
    /// If the image was staged in an earlier boot it is hashed again first.
    pub async fn apply<P: Pacer>(
        &mut self,
        expect: Level,
        buf: &mut PageBuf,
        pacer: &mut P,
    ) -> Result<Version, UpdateError> {
        if self.trial.is_some() {
            return Err(UpdateError::OnTrial);
        }
        let target = match (self.state.phase, self.state.target) {
            (Phase::Staged, Some(t)) => t,
            _ => return Err(UpdateError::NothingStaged),
        };
        if !self.verified {
            self.finish(buf, pacer).await?;
        }
        otadata::activate(
            &mut self.flash,
            &self.layout,
            self.slot,
            TrialParams {
                version: target.version,
                max_tries: self.cfg.max_tries,
                expect: expect as u8,
            },
        )?;
        // the switch is made; the record follows (if this store is lost, the next boot's
        // report says what happened)
        self.state.phase = Phase::Activated;
        let _ = self.save().await;
        log::info!("fwupdate: {} selected for the next boot", target.version);
        Ok(target.version)
    }

    /// Drop a download, a staged image, or a switch that has not been booted yet.
    pub async fn cancel(&mut self) -> Result<(), UpdateError> {
        if self.trial.is_some() {
            return Err(UpdateError::OnTrial);
        }
        if self.state.phase == Phase::Activated {
            otadata::settle(&mut self.flash, &self.layout, self.slot)?;
        }
        if self.state.phase != Phase::Idle {
            self.forget_target();
            self.save().await?;
        }
        Ok(())
    }

    /// The running image has proved healthy: it is the established firmware from now on.
    /// Does nothing unless the running image is on trial.
    pub async fn confirm(&mut self) -> Result<(), UpdateError> {
        if self.trial.is_none() {
            return Ok(());
        }
        otadata::confirm(&mut self.flash, &self.layout, self.slot)?;
        self.trial = None;
        log::info!("fwupdate: firmware {} confirmed", self.cfg.me.running);
        // an image that failed before and now proved healthy is no longer held against;
        // the memory of any other failed image stays (it must not be fetched again)
        if self
            .state
            .failed
            .is_some_and(|f| f.version == self.cfg.me.running)
        {
            self.state.failed = None;
        }
        self.forget_target();
        self.save().await
    }

    /// Give up the running image (only while it is on trial). `Ok(true)`: the previous image
    /// is selected again — reset the station.
    pub async fn reject(&mut self, reason: RejectReason) -> Result<bool, UpdateError> {
        Ok(otadata::reject(
            &mut self.flash,
            &self.layout,
            self.slot,
            reason,
        )?)
    }

    /// Give the flash handle and the store back.
    pub fn release(self) -> (F, S) {
        (self.flash, self.store)
    }
}

fn first8(sha: &[u8; 32]) -> [u8; 8] {
    let mut out = [0u8; 8];
    out.copy_from_slice(&sha[..8]);
    out
}

fn transfer<E: core::fmt::Debug>(e: E) -> UpdateError {
    log::warn!("fwupdate: transfer failed: {e:?}");
    UpdateError::Transfer
}

/// Read and check the 128 header bytes and the trailer: is `board` in the image?
async fn read_header<R: Read>(
    r: &mut R,
    board: &BoardId,
    buf: &mut PageBuf,
) -> Result<(Header, Holds), UpdateError> {
    let n = read_full(r, &mut buf.0[..HEADER_LEN])
        .await
        .map_err(transfer)?;
    let header = Header::parse(&buf.0[..n]).map_err(UpdateError::Header)?;
    let first = (header.trailer_len as usize).min(PAGE);
    if read_full(r, &mut buf.0[..first]).await.map_err(transfer)? < first {
        return Err(UpdateError::Truncated);
    }
    let holds = Holds::of(&buf.0[..first], board);
    skip_bytes(r, header.trailer_len as u64 - first as u64, buf).await?;
    Ok((header, holds))
}

async fn skip_bytes<R: Read>(r: &mut R, mut n: u64, buf: &mut PageBuf) -> Result<(), UpdateError> {
    while n > 0 {
        let want = n.min(PAGE as u64) as usize;
        let got = read_full(r, &mut buf.0[..want]).await.map_err(transfer)?;
        if got < want {
            return Err(UpdateError::Truncated);
        }
        n -= got as u64;
    }
    Ok(())
}
