//! The Solomon Systech SSD2683 (the 4.2" 400 × 300 glass of the Zectrix Note 4): a UC81xx-class
//! command set, not the SSD16xx one, behind the same conversion and refresh policy.
//!
//! What the controller wants (xiaozhi 2aadcea `boards/zectrix/zectrix-s3-epaper-4.2/
//! custom_lcd_display.cc` L726-945, and Zectrix's `zectrix_epd.cc` ca285c9 for the window):
//!
//! * every refresh starts from a hardware reset and the OTP waveform selection (00h 2Fh 2Eh,
//!   E9h 01h; Zectrix: "does not reliably accept a second refresh after its internal power-off
//!   without a fresh reset");
//! * one RAM (10h) with **two bits a pixel**: a full refresh takes 00b black, 01b white after a
//!   forced temperature (E0h 02h, E6h code, A5h) that selects the full waveform; a partial one
//!   takes the old bit then the new bit of every pixel (50h 77h, E0h 00h, A5h), so the driver
//!   keeps a 1-bit copy of the glass (the `shadow` the caller lends);
//! * a partial window 83h (X start, X end, Y start, Y end, 10 bits high byte first, then 01h);
//!   the data and the refresh cover it (Zectrix; xiaozhi sends whole frames);
//! * power on 04h, refresh 12h 00h, power off 02h 00h, each waited for; BUSY_N is **low**
//!   while the controller works.
//!
//! Differences from the vendor code: the temperature is the caller's (xiaozhi reads 40h back
//! over the data line turned around, which an `embedded-hal` SPI device cannot do); the default
//! is 25 °C.

use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::spi::SpiDevice;

use crate::convert::{pack_row, window_of, Glass, Mono, Rgb565Frame, Rotation, Window};
use crate::epd::{Error, Stage, Timeouts};
use crate::panel::{FlushReport, PanelError};
use crate::policy::{Decision, IdleAction, PolicyConfig, RefreshKind, RefreshPolicy};

/// Command bytes.
pub mod cmd {
    /// Panel setting.
    pub const PANEL_SETTING: u8 = 0x00;
    /// Power off (parameter 00h).
    pub const POWER_OFF: u8 = 0x02;
    /// Power on.
    pub const POWER_ON: u8 = 0x04;
    /// Deep sleep, with the check code A5h.
    pub const DEEP_SLEEP: u8 = 0x07;
    /// The data RAM, two bits a pixel.
    pub const DATA: u8 = 0x10;
    /// Display refresh (parameter 00h).
    pub const REFRESH: u8 = 0x12;
    /// VCOM and data interval.
    pub const CDI: u8 = 0x50;
    /// Partial window.
    pub const PARTIAL_WINDOW: u8 = 0x83;
    /// Temperature mode: 02h forced (full waveform), 00h sensor (partial).
    pub const TEMP_MODE: u8 = 0xE0;
    /// The forced temperature code.
    pub const TEMP: u8 = 0xE6;
    /// Latch the temperature.
    pub const TEMP_LATCH: u8 = 0xA5;
    /// Waveform from OTP (01h).
    pub const OTP: u8 = 0xE9;
}

/// The forced-temperature code of a temperature in °C (xiaozhi L807-817, Zectrix the same).
pub const fn temperature_code(celsius: i8) -> u8 {
    match celsius {
        i8::MIN..=5 => 232,
        6..=10 => 235,
        11..=20 => 238,
        21..=30 => 241,
        _ => 244,
    }
}

/// Two-bit codes of eight pixels: each pixel's `old` bit, then its `new` bit, the leftmost
/// pixel in the top two bits. A full refresh sends `old` = 0.
#[inline]
pub const fn codes(old: u8, new: u8) -> [u8; 2] {
    // (four pixels, a bit apart)
    const SPREAD: [u8; 16] = [
        0x00, 0x01, 0x04, 0x05, 0x10, 0x11, 0x14, 0x15, 0x40, 0x41, 0x44, 0x45, 0x50, 0x51, 0x54,
        0x55,
    ];
    [
        SPREAD[(old >> 4) as usize] << 1 | SPREAD[(new >> 4) as usize],
        SPREAD[(old & 15) as usize] << 1 | SPREAD[(new & 15) as usize],
    ]
}

/// Bytes of 1-bit pixels a strip of rows can hold (the codes take twice as many).
const ROW_MAX: usize = 128;

/// The controller on its bus (SPI mode 0, ≤ 8 MHz as the vendors run it; the device owns CS).
pub struct Ssd2683<SPI, DC, RST, BUSY, D> {
    spi: SPI,
    dc: DC,
    rst: RST,
    busy: BUSY,
    delay: D,
    t: Timeouts,
    waited_ms: u64,
}

type Res<T, SPI> = Result<T, Error<<SPI as embedded_hal_async::spi::ErrorType>::Error>>;

impl<SPI, DC, RST, BUSY, D> Ssd2683<SPI, DC, RST, BUSY, D>
where
    SPI: SpiDevice,
    DC: OutputPin,
    RST: OutputPin,
    BUSY: InputPin,
    D: DelayNs,
{
    /// Take the bus and pins. Nothing is sent.
    pub fn new(spi: SPI, dc: DC, rst: RST, busy: BUSY, delay: D, timeouts: Timeouts) -> Self {
        Self {
            spi,
            dc,
            rst,
            busy,
            delay,
            t: timeouts,
            waited_ms: 0,
        }
    }

    /// Give the bus and pins back.
    pub fn release(self) -> (SPI, DC, RST, BUSY, D) {
        (self.spi, self.dc, self.rst, self.busy, self.delay)
    }

    /// Milliseconds spent waiting since creation.
    pub fn waited_ms(&self) -> u64 {
        self.waited_ms
    }

    /// Whether the controller works (BUSY_N low).
    pub fn is_busy(&mut self) -> Res<bool, SPI> {
        self.busy.is_low().map_err(|_| Error::Pin)
    }

    /// Wait `ms` milliseconds.
    pub async fn delay_ms(&mut self, ms: u32) {
        if ms > 0 {
            self.delay.delay_ms(ms).await;
            self.waited_ms += ms as u64;
        }
    }

    /// Wait until the controller is idle; returns how long that took.
    pub async fn wait_idle(&mut self, stage: Stage, timeout_ms: u32) -> Res<u32, SPI> {
        let poll = self.t.busy_poll_ms.max(1);
        let mut waited = 0u32;
        loop {
            if !self.is_busy()? {
                return Ok(waited);
            }
            if waited >= timeout_ms {
                return Err(Error::BusyTimeout(stage));
            }
            self.delay_ms(poll).await;
            waited += poll;
        }
    }

    /// A command byte (D/C low).
    pub async fn command(&mut self, c: u8) -> Res<(), SPI> {
        self.dc.set_low().map_err(|_| Error::Pin)?;
        self.spi.write(&[c]).await.map_err(Error::Spi)
    }

    /// Parameter or RAM bytes (D/C high).
    pub async fn data(&mut self, d: &[u8]) -> Res<(), SPI> {
        self.dc.set_high().map_err(|_| Error::Pin)?;
        self.spi.write(d).await.map_err(Error::Spi)
    }

    /// A command with its parameters.
    pub async fn command_data(&mut self, c: u8, d: &[u8]) -> Res<(), SPI> {
        self.command(c).await?;
        if d.is_empty() {
            return Ok(());
        }
        self.data(d).await
    }

    /// The reset pulse, then the OTP waveform selection (xiaozhi `EPD_Init`, L754-773).
    pub async fn init(&mut self) -> Res<(), SPI> {
        self.rst.set_high().map_err(|_| Error::Pin)?;
        self.delay_ms(self.t.reset_pre_ms).await;
        self.rst.set_low().map_err(|_| Error::Pin)?;
        self.delay_ms(self.t.reset_low_ms).await;
        self.rst.set_high().map_err(|_| Error::Pin)?;
        self.delay_ms(self.t.reset_post_ms).await;
        self.wait_idle(Stage::Reset, self.t.short_ms).await?;
        self.command_data(cmd::PANEL_SETTING, &[0x2F, 0x2E]).await?;
        self.command_data(cmd::OTP, &[0x01]).await?;
        self.wait_idle(Stage::LoadWaveform, self.t.short_ms).await?;
        Ok(())
    }

    /// Select the full waveform by a forced temperature `code` ([`temperature_code`]; xiaozhi
    /// `EPD_Display` L819-826).
    pub async fn select_full(&mut self, code: u8) -> Res<(), SPI> {
        self.command_data(cmd::TEMP_MODE, &[0x02]).await?;
        self.command_data(cmd::TEMP, &[code]).await?;
        self.command(cmd::TEMP_LATCH).await?;
        self.wait_idle(Stage::LoadWaveform, self.t.short_ms).await?;
        Ok(())
    }

    /// Select the differential waveform and the window `w` (Zectrix
    /// `zectrix_epd_refresh_partial_1bpp`, `SetPartialWindow`).
    pub async fn select_partial(&mut self, w: Window) -> Res<(), SPI> {
        self.command_data(cmd::CDI, &[0x77]).await?;
        self.command_data(cmd::TEMP_MODE, &[0x00]).await?;
        self.command(cmd::TEMP_LATCH).await?;
        self.wait_idle(Stage::LoadWaveform, self.t.short_ms).await?;
        let [x0h, x0l] = (w.xb0 * 8).to_be_bytes();
        let [x1h, x1l] = (w.xb1 * 8 + 7).to_be_bytes();
        let [y0h, y0l] = w.y0.to_be_bytes();
        let [y1h, y1l] = w.y1.to_be_bytes();
        self.command_data(
            cmd::PARTIAL_WINDOW,
            &[x0h, x0l, x1h, x1l, y0h, y0l, y1h, y1l, 0x01],
        )
        .await
    }

    /// Fill the RAM over window `w`: `fill(row, old, new)` gives each panel row's old and new
    /// 1-bit bytes (`w.row_bytes()` each), sent as two-bit codes.
    pub async fn write<F>(&mut self, w: Window, mut fill: F) -> Res<(), SPI>
    where
        F: FnMut(u16, &mut [u8], &mut [u8]),
    {
        self.command(cmd::DATA).await?;
        let rb = w.row_bytes();
        let (mut old, mut new) = ([0u8; ROW_MAX], [0u8; ROW_MAX]);
        let mut out = [0u8; 2 * ROW_MAX];
        for y in w.y0..=w.y1 {
            fill(y, &mut old[..rb], &mut new[..rb]);
            for (i, (&o, &n)) in old[..rb].iter().zip(&new[..rb]).enumerate() {
                [out[2 * i], out[2 * i + 1]] = codes(o, n);
            }
            self.data(&out[..2 * rb]).await?;
        }
        Ok(())
    }

    /// Power on, refresh, power off, each waited for (`EPD_TurnOnDisplay`, L726-738). Returns
    /// the time the refresh itself kept BUSY_N low.
    pub async fn refresh(&mut self, stage: Stage, timeout_ms: u32) -> Res<u32, SPI> {
        self.command(cmd::POWER_ON).await?;
        self.wait_idle(Stage::PowerOn, self.t.short_ms).await?;
        self.command_data(cmd::REFRESH, &[0x00]).await?;
        let busy = self.wait_idle(stage, timeout_ms).await?;
        self.command_data(cmd::POWER_OFF, &[0x00]).await?;
        self.wait_idle(Stage::PowerOff, self.t.short_ms).await?;
        Ok(busy)
    }

    /// Deep sleep (07h A5h); only a hardware reset wakes the controller. The picture stays.
    pub async fn deep_sleep(&mut self) -> Res<(), SPI> {
        self.command_data(cmd::DEEP_SLEEP, &[0xA5]).await?;
        self.delay_ms(self.t.sleep_settle_ms).await;
        Ok(())
    }

    /// Drive RST and D/C low before the panel supply goes.
    pub fn park_pins(&mut self) -> Res<(), SPI> {
        self.rst.set_low().map_err(|_| Error::Pin)?;
        self.dc.set_low().map_err(|_| Error::Pin)
    }
}

/// Panel configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// The glass in RAM order.
    pub glass: Glass,
    /// How the logical picture sits on the glass.
    pub rotation: Rotation,
    /// Black/white decision.
    pub mono: Mono,
    /// Refresh policy.
    pub policy: PolicyConfig,
    /// Pulse widths and time-outs.
    pub timeouts: Timeouts,
}

impl Config {
    /// The defaults for `glass`, as [`crate::PanelConfig::new`] has them.
    pub const fn new(glass: Glass) -> Self {
        Self {
            glass,
            rotation: Rotation::R0,
            mono: Mono::Bayer4,
            policy: PolicyConfig::DEFAULT,
            timeouts: Timeouts::DEFAULT,
        }
    }
}

/// The glass of the Zectrix Note 4.
pub const GLASS_400X300: Glass = Glass {
    width: 400,
    height: 300,
};

/// The e-paper panel behind an RGB565 frame (see [`crate::panel::Panel`], whose contract it
/// keeps).
pub struct Panel<'a, SPI, DC, RST, BUSY, D> {
    epd: Ssd2683<SPI, DC, RST, BUSY, D>,
    cfg: Config,
    policy: RefreshPolicy,
    /// The glass as the last refreshes left it, 1 bit a pixel in RAM order.
    shadow: &'a mut [u8],
    temperature: u8,
    last: FlushReport,
}

type PRes<T, SPI> = Result<T, PanelError<<SPI as embedded_hal_async::spi::ErrorType>::Error>>;

impl<'a, SPI, DC, RST, BUSY, D> Panel<'a, SPI, DC, RST, BUSY, D>
where
    SPI: SpiDevice,
    DC: OutputPin,
    RST: OutputPin,
    BUSY: InputPin,
    D: DelayNs,
{
    /// Take the bus, pins and the shadow (`cfg.glass.frame_bytes()` long; panics otherwise).
    /// Nothing is sent until the first refresh.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        spi: SPI,
        dc: DC,
        rst: RST,
        busy: BUSY,
        delay: D,
        cfg: Config,
        shadow: &'a mut [u8],
    ) -> Self {
        assert_eq!(shadow.len(), cfg.glass.frame_bytes(), "shadow size");
        assert!(cfg.glass.row_bytes() <= ROW_MAX, "glass too wide");
        Self {
            epd: Ssd2683::new(spi, dc, rst, busy, delay, cfg.timeouts),
            policy: RefreshPolicy::new(cfg.policy),
            cfg,
            shadow,
            temperature: temperature_code(25),
            last: FlushReport::NOTHING,
        }
    }

    /// The temperature the next full refresh is driven for.
    pub fn set_temperature(&mut self, celsius: i8) {
        self.temperature = temperature_code(celsius);
    }

    /// The policy.
    pub fn policy(&self) -> &RefreshPolicy {
        &self.policy
    }

    /// The report of the most recent refresh.
    pub fn last_report(&self) -> FlushReport {
        self.last
    }

    /// The low-level driver.
    pub fn epd(&mut self) -> &mut Ssd2683<SPI, DC, RST, BUSY, D> {
        &mut self.epd
    }

    /// Give the bus and pins back.
    pub fn release(self) -> (SPI, DC, RST, BUSY, D) {
        self.epd.release()
    }

    fn check<F: Rgb565Frame>(&self, frame: &F) -> PRes<(), SPI> {
        if (frame.width(), frame.height()) == self.cfg.glass.logical(self.cfg.rotation) {
            Ok(())
        } else {
            Err(PanelError::FrameSize)
        }
    }

    /// Bring the dirty rectangles of `frame` to the glass (as [`crate::panel::Panel::flush`]).
    pub async fn flush<F, I>(&mut self, frame: &F, dirty: I, now_ms: u64) -> PRes<FlushReport, SPI>
    where
        F: Rgb565Frame,
        I: IntoIterator<Item = (i32, i32, i32, i32)>,
    {
        self.check(frame)?;
        let Some(window) = window_of(dirty, self.cfg.rotation, self.cfg.glass) else {
            return Ok(FlushReport::NOTHING);
        };
        match self.policy.decide(now_ms, false, false) {
            Decision::Full => self.refresh(frame, None, now_ms).await,
            Decision::Partial { wait_ms } => {
                self.epd.delay_ms(wait_ms).await;
                self.refresh(frame, Some(window), now_ms).await
            }
            Decision::Busy => Ok(FlushReport::NOTHING),
        }
    }

    /// Show the whole frame with a full refresh.
    pub async fn refresh_full<F: Rgb565Frame>(
        &mut self,
        frame: &F,
        now_ms: u64,
    ) -> PRes<FlushReport, SPI> {
        self.check(frame)?;
        self.refresh(frame, None, now_ms).await
    }

    /// A full refresh (`window` None) or a partial one over `window`.
    async fn refresh<F: Rgb565Frame>(
        &mut self,
        frame: &F,
        window: Option<Window>,
        now_ms: u64,
    ) -> PRes<FlushReport, SPI> {
        let t0 = self.epd.waited_ms();
        let (rot, mono, g) = (self.cfg.rotation, self.cfg.mono, self.cfg.glass);
        let rb = g.row_bytes();
        let w = window.unwrap_or(Window::full(g));
        let (stage, timeout) = match window {
            None => (Stage::FullRefresh, self.cfg.timeouts.full_ms),
            Some(_) => (Stage::PartialRefresh, self.cfg.timeouts.partial_ms),
        };
        let temperature = self.temperature;
        let shadow = &mut *self.shadow;
        let epd = &mut self.epd;
        let r: Result<u32, Error<SPI::Error>> = async {
            epd.init().await?;
            match window {
                None => epd.select_full(temperature).await?,
                Some(w) => epd.select_partial(w).await?,
            }
            epd.write(w, |py, old, new| {
                pack_row(frame, rot, mono, py, w.xb0 as usize, new);
                let at = py as usize * rb + w.xb0 as usize;
                let row = &mut shadow[at..at + new.len()];
                if window.is_some() {
                    old.copy_from_slice(row);
                } else {
                    old.fill(0);
                }
                row.copy_from_slice(new);
            })
            .await?;
            epd.refresh(stage, timeout).await
        }
        .await;
        let kind = if window.is_some() {
            RefreshKind::Partial
        } else {
            RefreshKind::Full
        };
        match r {
            Ok(busy_ms) => {
                let total_ms = (self.epd.waited_ms() - t0) as u32;
                self.policy
                    .note_refresh(kind, now_ms + total_ms as u64, false);
                self.last = FlushReport {
                    kind: Some(kind),
                    window: Some(w),
                    total_ms,
                    busy_ms,
                };
                Ok(self.last)
            }
            Err(e) => {
                // (the shadow may be ahead of the glass: the next refresh is a full one)
                self.policy.note_lost(false);
                Err(e.into())
            }
        }
    }

    /// Housekeeping while nothing changes (as [`crate::panel::Panel::idle`]; the booster is
    /// never left on here).
    pub async fn idle<F: Rgb565Frame>(&mut self, frame: &F, now_ms: u64) -> PRes<IdleAction, SPI> {
        let action = self.policy.idle_action(now_ms);
        match action {
            IdleAction::None | IdleAction::PowerOffAnalog => {}
            IdleAction::FullRefresh => {
                self.refresh_full(frame, now_ms).await?;
            }
            IdleAction::Sleep => self.sleep().await?,
        }
        Ok(action)
    }

    /// Deep sleep; the next refresh is a full one.
    pub async fn sleep(&mut self) -> PRes<(), SPI> {
        if self.policy.asleep() {
            return Ok(());
        }
        let r = self.epd.deep_sleep().await;
        self.policy.note_lost(r.is_ok());
        r.map_err(PanelError::Epd)
    }

    /// Sleep, then drive RST and D/C low: the supply may go.
    pub async fn prepare_power_cut(&mut self) -> PRes<(), SPI> {
        let slept = self.sleep().await;
        let parked = self.epd.park_pins().map_err(PanelError::Epd);
        slept.and(parked)
    }

    /// The panel lost power or was reset behind the driver's back.
    pub fn mark_lost(&mut self) {
        self.policy.note_lost(false);
    }
}
