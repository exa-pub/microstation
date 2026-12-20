//! The panel as the station sees it: "here is the RGB565 frame, these rectangles changed".
//!
//! [`Panel`] puts the pieces together: [`crate::convert`] turns the dirty area into 1-bit rows,
//! [`crate::policy`] chooses between a partial and a full refresh and paces them, and
//! [`crate::epd::Ssd16xx`] talks to the controller. [`Panel::flush`] returns when the picture is
//! on the glass, which is the contract of `station::platform::Display::flush`.
//!
//! ## What a refresh consists of
//!
//! *Full* (first picture, after sleep or an error, every N partial updates): reset and full
//! init, the whole frame into **both** RAM planes, the full waveform. The controller is then
//! left idle with its booster off.
//!
//! *Partial*: if the previous refresh was a full one, reset and partial init first (the
//! vendor's `EPD_Init_Partial`, which also starts the booster — done lazily here so that the
//! booster never idles after a full refresh). Then the dirty window into the "new" plane and
//! the partial waveform.
//!
//! ## The "old" plane ([`OldRam`])
//!
//! A partial update drives only pixels whose value differs between the two RAM planes, so the
//! "old" plane has to hold what is on the glass. How a part keeps it is its
//! [`crate::epd::OldPicture`]; on the SSD1681 the configuration chooses. The vendor enables the controller's *RAM
//! ping-pong* and rewrites the whole frame every time. With windows the ping-pong needs care:
//! if the controller exchanges the planes, the plane written next is one update behind
//! everywhere the last update touched. [`OldRam::PingPong`] therefore writes the union of the
//! current and the previous dirty window — correct whether the controller exchanges the planes
//! or copies one to the other. [`OldRam::Explicit`] is the fallback that does not rely on the
//! option at all: ping-pong off, and the window is written to the "old" plane after each update
//! (what GxEPD2 does on this controller). `tests/panel_sim.rs` checks both against a simulated
//! controller under both readings of the ping-pong. A part that keeps the reference itself (the
//! SSD1608 class) takes the ping-pong strategy without the option byte; the SSD1677 takes the
//! explicit one.

use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::spi::SpiDevice;

use crate::convert::{pack_row, window_of, Mono, Rgb565Frame, Rotation, Window};
use crate::epd::{Error, OldPicture, Ram, Spec, Ssd16xx, Stage, Timeouts};
use crate::policy::{Decision, IdleAction, PolicyConfig, RefreshKind, RefreshPolicy};

/// How the "old" RAM plane is kept equal to the glass (see the module documentation); a part
/// without the choice ([`OldPicture`]) takes its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OldRam {
    /// The vendor's display option (ping-pong on); each partial update writes the union of the
    /// current and the previous dirty window.
    #[default]
    PingPong,
    /// Ping-pong off; each partial update writes its window to both planes (new before, old
    /// after the update).
    Explicit,
}

/// What happens to the controller's booster around a partial update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PartialPower {
    /// The vendor's sequence (0xCF): on, drive, off. Nothing to manage.
    #[default]
    CyclePerUpdate,
    /// Leave the booster running (0xCC), which should save ≈ 0.2 s per update in a burst. The
    /// caller must run [`Panel::idle`] so that it is switched off when the burst is over.
    /// Experimental: not exercised by the vendor's code.
    StayOn,
}

/// Panel configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelConfig {
    /// The part and its glass.
    pub spec: &'static Spec,
    /// How the logical picture sits on the glass.
    pub rotation: Rotation,
    /// Black/white decision.
    pub mono: Mono,
    /// "Old" plane strategy.
    pub old_ram: OldRam,
    /// Booster strategy.
    pub partial_power: PartialPower,
    /// Refresh policy.
    pub policy: PolicyConfig,
    /// Pulse widths and time-outs.
    pub timeouts: Timeouts,
}

impl PanelConfig {
    /// The defaults for `spec`: rotation R0, dithered (Bayer 4×4), the vendor's ping-pong and
    /// booster sequence, [`PolicyConfig::DEFAULT`], [`Timeouts::DEFAULT`].
    pub const fn new(spec: &'static Spec) -> Self {
        Self {
            spec,
            rotation: Rotation::R0,
            mono: Mono::Bayer4,
            old_ram: OldRam::PingPong,
            partial_power: PartialPower::CyclePerUpdate,
            policy: PolicyConfig::DEFAULT,
            timeouts: Timeouts::DEFAULT,
        }
    }

    /// The strategy for the old plane: the configured one where the part has the choice.
    fn ping_pong(&self) -> bool {
        match self.spec.old_picture {
            OldPicture::Selectable => self.old_ram == OldRam::PingPong,
            OldPicture::Kept => true,
            OldPicture::Written => false,
        }
    }
}

/// Panel failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelError<E> {
    /// The controller or its bus failed; the next refresh starts from a reset.
    Epd(Error<E>),
    /// The frame is not the glass's size (turned by the rotation).
    FrameSize,
}

impl<E> From<Error<E>> for PanelError<E> {
    fn from(e: Error<E>) -> Self {
        PanelError::Epd(e)
    }
}

impl<E: core::fmt::Debug> core::fmt::Display for PanelError<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            PanelError::Epd(e) => write!(f, "{e}"),
            PanelError::FrameSize => f.write_str("frame does not fit the glass"),
        }
    }
}

impl<E: core::fmt::Debug> core::error::Error for PanelError<E> {}

/// What a call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlushReport {
    /// The refresh that ran, if any.
    pub kind: Option<RefreshKind>,
    /// The RAM window written for the "new" plane.
    pub window: Option<Window>,
    /// Time the call spent waiting, in milliseconds: pacing gap, reset pulses, BUSY. The SPI
    /// transfers themselves are not counted (about 4 ms per full RAM plane at 10 MHz).
    pub total_ms: u32,
    /// Of that, the time BUSY was high for the update itself.
    pub busy_ms: u32,
}

impl FlushReport {
    /// Nothing was dirty.
    pub const NOTHING: FlushReport = FlushReport {
        kind: None,
        window: None,
        total_ms: 0,
        busy_ms: 0,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Unknown controller state (start, sleep, power cut, error): a full refresh is needed.
    Lost,
    /// A full refresh is on the glass; the controller still has the full-refresh setup.
    FullShown,
    /// Partial setup loaded.
    Partial,
}

/// The e-paper panel behind an RGB565 frame.
pub struct Panel<SPI, DC, RST, BUSY, D> {
    epd: Ssd16xx<SPI, DC, RST, BUSY, D>,
    cfg: PanelConfig,
    policy: RefreshPolicy,
    mode: Mode,
    prev: Option<Window>,
    last: FlushReport,
}

type Res<T, SPI> = Result<T, PanelError<<SPI as embedded_hal_async::spi::ErrorType>::Error>>;

impl<SPI, DC, RST, BUSY, D> Panel<SPI, DC, RST, BUSY, D>
where
    SPI: SpiDevice,
    DC: OutputPin,
    RST: OutputPin,
    BUSY: InputPin,
    D: DelayNs,
{
    /// Take the bus and pins. Nothing is sent until the first refresh. The panel supply
    /// must be on.
    pub fn new(spi: SPI, dc: DC, rst: RST, busy: BUSY, delay: D, cfg: PanelConfig) -> Self {
        Self {
            epd: Ssd16xx::new(spi, dc, rst, busy, delay, cfg.spec, cfg.timeouts),
            policy: RefreshPolicy::new(cfg.policy),
            cfg,
            mode: Mode::Lost,
            prev: None,
            last: FlushReport::NOTHING,
        }
    }

    /// The configuration.
    pub fn config(&self) -> &PanelConfig {
        &self.cfg
    }

    /// Change how pixels are quantised (applies from the next refresh; already displayed areas
    /// are not redrawn).
    pub fn set_mono(&mut self, mono: Mono) {
        self.cfg.mono = mono;
    }

    /// The policy (counters, configuration).
    pub fn policy(&self) -> &RefreshPolicy {
        &self.policy
    }

    /// Replace the policy configuration.
    pub fn set_policy(&mut self, cfg: PolicyConfig) {
        self.cfg.policy = cfg;
        self.policy.set_config(cfg);
    }

    /// The low-level driver, for diagnostics.
    pub fn epd(&mut self) -> &mut Ssd16xx<SPI, DC, RST, BUSY, D> {
        &mut self.epd
    }

    /// The report of the most recent refresh.
    pub fn last_report(&self) -> FlushReport {
        self.last
    }

    /// Give the bus and pins back.
    pub fn release(self) -> (SPI, DC, RST, BUSY, D) {
        self.epd.release()
    }

    fn check<F: Rgb565Frame>(&self, frame: &F) -> Res<(), SPI> {
        if (frame.width(), frame.height()) == self.cfg.spec.glass.logical(self.cfg.rotation) {
            Ok(())
        } else {
            Err(PanelError::FrameSize)
        }
    }

    fn lost(&mut self, asleep: bool) {
        self.mode = Mode::Lost;
        self.prev = None;
        self.policy.note_lost(asleep);
    }

    /// Bring the dirty rectangles of `frame` to the glass. `dirty` are **logical** rectangles
    /// `(x, y, w, h)` (the fields of `uikit::Rect`); `now_ms` is the caller's monotonic clock.
    ///
    /// Returns when the picture is visible. If the minimum gap between partial updates has not
    /// passed yet, the call waits for it first. On an error the panel is marked lost, so the
    /// next call starts with a reset and a full refresh.
    pub async fn flush<F, I>(&mut self, frame: &F, dirty: I, now_ms: u64) -> Res<FlushReport, SPI>
    where
        F: Rgb565Frame,
        I: IntoIterator<Item = (i32, i32, i32, i32)>,
    {
        self.check(frame)?;
        let Some(window) = window_of(dirty, self.cfg.rotation, self.cfg.spec.glass) else {
            return Ok(FlushReport::NOTHING);
        };
        match self.policy.decide(now_ms, false, false) {
            Decision::Full => self.full(frame, now_ms).await,
            Decision::Partial { wait_ms } => {
                let t0 = self.epd.waited_ms();
                self.epd.delay_ms(wait_ms).await;
                self.partial(frame, window, now_ms, t0).await
            }
            // decide() was told the controller is not busy; the driver waits for BUSY itself
            Decision::Busy => Ok(FlushReport::NOTHING),
        }
    }

    /// Show the whole frame with a full refresh, whatever the policy says.
    pub async fn refresh_full<F: Rgb565Frame>(
        &mut self,
        frame: &F,
        now_ms: u64,
    ) -> Res<FlushReport, SPI> {
        self.check(frame)?;
        self.full(frame, now_ms).await
    }

    async fn full<F: Rgb565Frame>(&mut self, frame: &F, now_ms: u64) -> Res<FlushReport, SPI> {
        let t0 = self.epd.waited_ms();
        let (rot, mono) = (self.cfg.rotation, self.cfg.mono);
        let full = Window::full(self.cfg.spec.glass);
        // (a part that keeps the reference itself has no old plane to write)
        let planes = if self.cfg.spec.old_picture == OldPicture::Kept {
            &[Ram::New][..]
        } else {
            &[Ram::New, Ram::Old][..]
        };
        let r: Result<u32, Error<SPI::Error>> = async {
            self.epd.init_full().await?;
            for &ram in planes {
                self.epd
                    .write_ram(ram, full, |py, out| pack_row(frame, rot, mono, py, 0, out))
                    .await?;
            }
            self.epd.update_full().await
        }
        .await;
        match r {
            Ok(busy_ms) => {
                self.mode = Mode::FullShown;
                self.prev = None;
                let total_ms = (self.epd.waited_ms() - t0) as u32;
                self.policy
                    .note_refresh(RefreshKind::Full, now_ms + total_ms as u64, false);
                self.last = FlushReport {
                    kind: Some(RefreshKind::Full),
                    window: Some(full),
                    total_ms,
                    busy_ms,
                };
                Ok(self.last)
            }
            Err(e) => {
                self.lost(false);
                Err(e.into())
            }
        }
    }

    async fn partial<F: Rgb565Frame>(
        &mut self,
        frame: &F,
        window: Window,
        now_ms: u64,
        t0: u64,
    ) -> Res<FlushReport, SPI> {
        let (rot, mono) = (self.cfg.rotation, self.cfg.mono);
        let ping_pong = self.cfg.ping_pong();
        let stay_on = self.cfg.partial_power == PartialPower::StayOn;
        let write = match (ping_pong, self.prev) {
            (true, Some(prev)) => window.union(prev),
            _ => window,
        };
        let short = self.epd.timeouts().short_ms;
        let need_init = self.mode != Mode::Partial;
        let r: Result<u32, Error<SPI::Error>> = async {
            if need_init {
                self.epd.init_partial(ping_pong).await?;
            } else {
                self.epd.wait_idle(Stage::Idle, short).await?;
            }
            self.epd
                .write_ram(Ram::New, write, |py, out| {
                    pack_row(frame, rot, mono, py, write.xb0 as usize, out)
                })
                .await?;
            let busy_ms = self.epd.update_partial(stay_on).await?;
            if !ping_pong {
                self.epd
                    .write_ram(Ram::Old, window, |py, out| {
                        pack_row(frame, rot, mono, py, window.xb0 as usize, out)
                    })
                    .await?;
            }
            Ok(busy_ms)
        }
        .await;
        match r {
            Ok(busy_ms) => {
                self.mode = Mode::Partial;
                self.prev = Some(window);
                let total_ms = (self.epd.waited_ms() - t0) as u32;
                self.policy
                    .note_refresh(RefreshKind::Partial, now_ms + total_ms as u64, stay_on);
                self.last = FlushReport {
                    kind: Some(RefreshKind::Partial),
                    window: Some(write),
                    total_ms,
                    busy_ms,
                };
                Ok(self.last)
            }
            Err(e) => {
                self.lost(false);
                Err(e.into())
            }
        }
    }

    /// Housekeeping while nothing changes: does what [`RefreshPolicy::idle_action`] asks for at
    /// `now_ms` (at most one action per call) and reports it. `frame` is the current picture
    /// (needed for a clean-up full refresh).
    pub async fn idle<F: Rgb565Frame>(&mut self, frame: &F, now_ms: u64) -> Res<IdleAction, SPI> {
        let action = self.policy.idle_action(now_ms);
        match action {
            IdleAction::None => {}
            IdleAction::PowerOffAnalog => match self.epd.power_off().await {
                Ok(_) => self.policy.note_analog_off(),
                Err(e) => {
                    self.lost(false);
                    return Err(e.into());
                }
            },
            IdleAction::FullRefresh => {
                self.refresh_full(frame, now_ms).await?;
            }
            IdleAction::Sleep => self.sleep().await?,
        }
        Ok(action)
    }

    /// Put the controller into deep sleep (≈ 2 µA). The picture stays; the next refresh is a
    /// full one.
    pub async fn sleep(&mut self) -> Res<(), SPI> {
        if self.policy.asleep() {
            // BUSY is high in deep sleep: nothing may be sent, and nothing needs to be
            return Ok(());
        }
        let r: Result<(), Error<SPI::Error>> = async {
            if self.policy.analog_on() {
                self.epd.power_off().await?;
            }
            self.epd.deep_sleep().await
        }
        .await;
        match r {
            Ok(()) => {
                self.lost(true);
                Ok(())
            }
            Err(e) => {
                self.lost(false);
                Err(e.into())
            }
        }
    }

    /// Prepare for the panel supply being switched off sleep the controller and
    /// drive RST and D/C low. Call this, then cut the supply; after switching it on again just
    /// refresh (the driver resets the controller).
    pub async fn prepare_power_cut(&mut self) -> Res<(), SPI> {
        // park the pins even if the controller did not answer (it may be unpowered already)
        let slept = self.sleep().await;
        let parked = self.epd.park_pins().map_err(PanelError::Epd);
        slept.and(parked)
    }

    /// Tell the driver that the panel lost power or was reset behind its back.
    pub fn mark_lost(&mut self) {
        self.lost(false);
    }
}
