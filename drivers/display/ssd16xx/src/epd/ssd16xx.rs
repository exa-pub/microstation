//! The SSD16xx driver: the vendor's sequences as small async steps, generic over `embedded-hal`
//! 1.0, the part and its glass given as data ([`super::Spec`]). The steps are the SSD1681's; the
//! other parts differ only in what the spec holds.
//!
//! For the SSD1681 the reference is the factory program of Waveshare's ESP32-S3-ePaper-1.54,
//! `port_display.cpp` (`github.com/waveshareteam/ESP32-S3-ePaper-1.54`, commit `16ab0e8`); the
//! line numbers in the comments below point into that file. The other parts' sources and
//! differences are in [`super::spec`].
//! `tests/epd_sequences.rs` replays every sequence against a mock bus and compares it byte for
//! byte with a transcription of the vendor code.
//!
//! Deliberate differences from the vendor code (each one is asserted by a test):
//!
//! * **D1 — one RAM orientation.** The vendor's full-refresh init selects reversed gate scanning
//!   and a decrementing Y counter starting at row 199 (`0x01: C7 00 01`, `0x11: 01`, lines
//!   221–229, 241) and its partial init falls back to the power-on values after a hardware reset
//!   (normal scan, incrementing from row 0). Both show a buffer the same way up, but a row is
//!   stored at *different RAM addresses* in the two modes. The vendor never notices because its
//!   base image is blank. This driver always shows real content with a full refresh and then
//!   continues with partial updates against it, so it uses the power-on orientation in both
//!   modes (`0x01: C7 00 00`, `0x11: 03`, windows counted upwards). A glass whose first gate
//!   line is at the bottom ([`Spec::flip_y`]) gets the same treatment upside down: Y
//!   decrementing from the last row in both modes.
//! * **D2 — no command while BUSY.** The vendor sends the address-counter commands right after
//!   master activation and only then waits (lines 239–242). The panel datasheet (note 1.5-4)
//!   forbids commands while BUSY is high; this driver waits first.
//! * **D3 — explicit RAM window.** The vendor always writes all 5000 bytes and relies on the
//!   address counter wrapping around. This driver sets window and counter (0x44, 0x45, 0x4E,
//!   0x4F) before every RAM write, which is what makes partial windows possible.
//! * **D4 — one SPI transaction per parameter block** instead of one per byte (the datasheet
//!   allows CS# to stay low over the parameters, and the vendor does the same for bulk data).
//! * **D5 — time-outs** on every BUSY wait; the vendor loops forever (line 59–63).

use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::spi::SpiDevice;

use super::cmd;
use super::spec::{c, Cmd, OldPicture, Spec};
use crate::convert::Window;

/// Which wait ran out of time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// BUSY did not go low after the hardware reset (panel unpowered? BUSY pin wrong?).
    Reset,
    /// After the software reset.
    SwReset,
    /// Loading temperature and waveform (0x22 = 0xB1).
    LoadWaveform,
    /// After writing the LUT register.
    LutWrite,
    /// DC/DC power-on (0x22 = 0xC0).
    PowerOn,
    /// The full update.
    FullRefresh,
    /// A partial update.
    PartialRefresh,
    /// DC/DC power-off.
    PowerOff,
    /// The controller was still busy when a new operation was about to start.
    Idle,
}

/// Driver failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    /// The SPI bus failed.
    Spi(E),
    /// A control pin failed.
    Pin,
    /// BUSY stayed high longer than the time-out of the stage.
    BusyTimeout(Stage),
}

impl<E: core::fmt::Debug> core::fmt::Display for Error<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::Spi(e) => write!(f, "e-paper SPI error: {e:?}"),
            Error::Pin => f.write_str("e-paper control pin error"),
            Error::BusyTimeout(s) => write!(f, "e-paper busy time-out ({s:?})"),
        }
    }
}

impl<E: core::fmt::Debug> core::error::Error for Error<E> {}

/// The two RAM planes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ram {
    /// Command 0x24: the picture to show.
    New = cmd::WRITE_RAM_BW as isize,
    /// Command 0x26: the picture a partial update compares against.
    Old = cmd::WRITE_RAM_OLD as isize,
}

/// Time-outs and pulse widths, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// RST high before the pulse (vendor: 50, `port_display.cpp`:211).
    pub reset_pre_ms: u32,
    /// RST low (vendor: 20, line 213; the datasheet asks for 10).
    pub reset_low_ms: u32,
    /// RST high after the pulse (vendor: 50, line 215).
    pub reset_post_ms: u32,
    /// How often BUSY is sampled (vendor: 5, line 61).
    pub busy_poll_ms: u32,
    /// Limit for the short waits (after reset, software reset, LUT write, power on/off).
    pub short_ms: u32,
    /// Limit for a partial update (expected ≈ 0.35–0.6 s).
    pub partial_ms: u32,
    /// Limit for a full update (expected ≈ 1.7 s; several seconds near 0 °C).
    pub full_ms: u32,
    /// Settling time after the deep-sleep command (Waveshare library: 100, `EPD_1in54_V2.c`:381).
    pub sleep_settle_ms: u32,
}

impl Timeouts {
    /// The vendor's pulse widths and generous limits.
    pub const DEFAULT: Timeouts = Timeouts {
        reset_pre_ms: 50,
        reset_low_ms: 20,
        reset_post_ms: 50,
        busy_poll_ms: 5,
        short_ms: 1_000,
        partial_ms: 3_000,
        full_ms: 10_000,
        sleep_settle_ms: 100,
    };
}

impl Default for Timeouts {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Rows are converted and sent in strips of at most this many bytes (10 full rows): the only
/// buffer the driver needs, on the stack.
pub const STRIP_BYTES: usize = 250;

/// The display option bytes of `EPD_Init_Partial` (`port_display.cpp`:279–289): all zero except
/// byte 6 = 0x40, "RAM ping-pong" for display mode 2.
pub const DISPLAY_OPTION_PING_PONG: [u8; 10] =
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00];
/// The same register with ping-pong off (the power-on value).
pub const DISPLAY_OPTION_PLAIN: [u8; 10] = [0x00; 10];

/// The controller on its bus, the part and glass as `spec` says.
///
/// * `SPI`: the panel as an SPI device (mode 0, MSB first, ≤ 20 MHz; the device owns CS).
/// * `DC`: data/command, `RST`: reset (active low), `BUSY`: input, high = busy.
/// * `D`: a delay source.
pub struct Ssd16xx<SPI, DC, RST, BUSY, D> {
    spec: &'static Spec,
    spi: SPI,
    dc: DC,
    rst: RST,
    busy: BUSY,
    delay: D,
    t: Timeouts,
    waited_ms: u64,
}

type Res<T, SPI> = Result<T, Error<<SPI as embedded_hal_async::spi::ErrorType>::Error>>;

impl<SPI, DC, RST, BUSY, D> Ssd16xx<SPI, DC, RST, BUSY, D>
where
    SPI: SpiDevice,
    DC: OutputPin,
    RST: OutputPin,
    BUSY: InputPin,
    D: DelayNs,
{
    /// Take the bus and pins. Nothing is sent; RST is left as it is.
    pub fn new(
        spi: SPI,
        dc: DC,
        rst: RST,
        busy: BUSY,
        delay: D,
        spec: &'static Spec,
        timeouts: Timeouts,
    ) -> Self {
        Self {
            spec,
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

    /// The part and glass.
    pub fn spec(&self) -> &'static Spec {
        self.spec
    }

    /// The time-outs in use.
    pub fn timeouts(&self) -> &Timeouts {
        &self.t
    }

    /// Milliseconds this driver has spent waiting (delays and BUSY polls) since it was created.
    /// The difference around a call is how long the panel kept the caller.
    pub fn waited_ms(&self) -> u64 {
        self.waited_ms
    }

    /// Whether BUSY is high right now.
    pub fn is_busy(&mut self) -> Res<bool, SPI> {
        self.busy.is_high().map_err(|_| Error::Pin)
    }

    /// Wait `ms` milliseconds (accounted in [`Self::waited_ms`]).
    pub async fn delay_ms(&mut self, ms: u32) {
        if ms > 0 {
            self.delay.delay_ms(ms).await;
            self.waited_ms += ms as u64;
        }
    }

    /// Wait until BUSY is low; returns how long that took. `Err(BusyTimeout(stage))` after
    /// `timeout_ms`.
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

    /// Send a command byte (D/C low).
    pub async fn command(&mut self, c: u8) -> Res<(), SPI> {
        self.dc.set_low().map_err(|_| Error::Pin)?;
        self.spi.write(&[c]).await.map_err(Error::Spi)
    }

    /// Send parameter or RAM bytes (D/C high).
    pub async fn data(&mut self, d: &[u8]) -> Res<(), SPI> {
        self.dc.set_high().map_err(|_| Error::Pin)?;
        self.spi.write(d).await.map_err(Error::Spi)
    }

    /// A command with its parameters (none: the command alone).
    pub async fn command_data(&mut self, c: u8, d: &[u8]) -> Res<(), SPI> {
        self.command(c).await?;
        if d.is_empty() {
            return Ok(());
        }
        self.data(d).await
    }

    /// The hardware reset pulse (`port_display.cpp`:210–215). Also the only way out of deep sleep.
    /// Registers return to their power-on values; the RAM planes keep their content.
    pub async fn hw_reset(&mut self) -> Res<(), SPI> {
        self.rst.set_high().map_err(|_| Error::Pin)?;
        self.delay_ms(self.t.reset_pre_ms).await;
        self.rst.set_low().map_err(|_| Error::Pin)?;
        self.delay_ms(self.t.reset_low_ms).await;
        self.rst.set_high().map_err(|_| Error::Pin)?;
        self.delay_ms(self.t.reset_post_ms).await;
        Ok(())
    }

    /// Send a table: each command, then its wait for BUSY if it has one.
    pub async fn run(&mut self, table: &[Cmd<'_>]) -> Res<(), SPI> {
        for c in table {
            self.command_data(c.cmd, c.data).await?;
            if let Some(stage) = c.wait {
                self.wait_idle(stage, self.t.short_ms).await?;
            }
        }
        Ok(())
    }

    /// Driver output control (gate count from the glass) and the data entry mode; the spec's
    /// registers follow.
    fn registers(&self) -> [Cmd<'static>; 2] {
        let spec = self.spec;
        [
            c(cmd::DRIVER_OUTPUT, &spec.driver_output),
            c(cmd::DATA_ENTRY, core::slice::from_ref(&spec.data_entry)),
        ]
    }

    /// Reset and configure for a full refresh (`EPD_Init`, `port_display.cpp`:209–245, with the
    /// differences D1 and D2 of the module documentation). Afterwards both RAM planes can be
    /// written and [`Self::update_full`] shows them.
    pub async fn init_full(&mut self) -> Res<(), SPI> {
        self.hw_reset().await?;
        self.wait_idle(Stage::Reset, self.t.short_ms).await?;
        if self.spec.sw_reset {
            self.command(cmd::SW_RESET).await?;
            self.wait_idle(Stage::SwReset, self.t.short_ms).await?;
        }
        self.run(&self.registers()).await?;
        self.run(self.spec.setup).await?;
        let window = WindowBytes::new(self.spec, Window::full(self.spec.glass));
        let window = window.cmds();
        self.run(&window[..2]).await?;
        // (the SSD1681's: border, temperature, load the waveform; the vendor sets the address
        // counter before waiting, D2)
        self.run(self.spec.after_window).await?;
        self.run(&window[2..]).await?;
        self.run(self.spec.full_lut).await
    }

    /// Reset and configure for partial updates (`EPD_Init_Partial`,
    /// `port_display.cpp`:267–298): partial waveform, display option, border, DC/DC on.
    ///
    /// `ping_pong` selects the vendor's display option (the controller exchanges the RAM planes
    /// after each update) or the plain power-on value (the caller keeps the "old" plane current
    /// itself); only a part with [`OldPicture::Selectable`] has the option.
    pub async fn init_partial(&mut self, ping_pong: bool) -> Res<(), SPI> {
        self.hw_reset().await?;
        self.wait_idle(Stage::Reset, self.t.short_ms).await?;
        if self.spec.partial_setup {
            self.run(&self.registers()).await?;
            self.run(self.spec.setup).await?;
        }
        self.run(self.spec.partial_lut).await?;
        if self.spec.old_picture == OldPicture::Selectable {
            let option = if ping_pong {
                &DISPLAY_OPTION_PING_PONG
            } else {
                &DISPLAY_OPTION_PLAIN
            };
            self.command_data(cmd::DISPLAY_OPTION, option).await?;
        }
        self.command_data(cmd::BORDER, &[0x80]).await?;
        self.command_data(cmd::UPDATE_CTRL2, &[self.spec.seq.power_on])
            .await?;
        self.command(cmd::MASTER_ACTIVATE).await?;
        self.wait_idle(Stage::PowerOn, self.t.short_ms).await?;
        Ok(())
    }

    /// Select a RAM window and put the address counter on its first byte (X and Y incrementing,
    /// see D1 and D3).
    pub async fn set_window(&mut self, w: Window) -> Res<(), SPI> {
        let w = WindowBytes::new(self.spec, w);
        self.run(&w.cmds()).await
    }

    /// Fill a window of one RAM plane. `fill(row, out)` is called once per panel row of the
    /// window, top to bottom, and writes `window.row_bytes()` bytes (MSB = leftmost pixel,
    /// 1 = white). Rows are sent in strips of at most [`STRIP_BYTES`].
    pub async fn write_ram<F>(&mut self, ram: Ram, window: Window, mut fill: F) -> Res<(), SPI>
    where
        F: FnMut(u16, &mut [u8]),
    {
        self.set_window(window).await?;
        self.command(ram as u8).await?;
        let rb = window.row_bytes();
        let rows_per_strip = STRIP_BYTES / rb;
        let mut strip = [0u8; STRIP_BYTES];
        let mut y = window.y0;
        let end = window.y1 + 1;
        while y < end {
            let n = rows_per_strip.min((end - y) as usize);
            for (i, row) in strip[..n * rb].chunks_exact_mut(rb).enumerate() {
                fill(y + i as u16, row);
            }
            self.data(&strip[..n * rb]).await?;
            y += n as u16;
        }
        Ok(())
    }

    async fn activate(&mut self, sequence: u8, stage: Stage, timeout_ms: u32) -> Res<u32, SPI> {
        self.command_data(cmd::UPDATE_CTRL2, &[sequence]).await?;
        self.command(cmd::MASTER_ACTIVATE).await?;
        self.wait_idle(stage, timeout_ms).await
    }

    /// Show the RAM with the full waveform (`EPD_TurnOnDisplay`, lines 195–200). Returns the time
    /// BUSY was high.
    pub async fn update_full(&mut self) -> Res<u32, SPI> {
        self.activate(self.spec.seq.full, Stage::FullRefresh, self.t.full_ms)
            .await
    }

    /// Show the RAM with the partial waveform (`EPD_TurnOnDisplayPart`, lines 202–207). With
    /// `stay_on` the DC/DC keeps running afterwards (see [`super::seq::DISPLAY_PARTIAL_STAY_ON`]).
    /// Returns the time BUSY was high.
    pub async fn update_partial(&mut self, stay_on: bool) -> Res<u32, SPI> {
        let s = if stay_on {
            self.spec.seq.partial_stay_on
        } else {
            self.spec.seq.partial
        };
        self.activate(s, Stage::PartialRefresh, self.t.partial_ms)
            .await
    }

    /// Switch the DC/DC and the oscillator off (only needed after `update_partial(true)`).
    pub async fn power_off(&mut self) -> Res<u32, SPI> {
        self.activate(self.spec.seq.power_off, Stage::PowerOff, self.t.short_ms)
            .await
    }

    /// Enter deep sleep mode 1 (≈ 2 µA; panel datasheet p. 12). The picture stays on the glass.
    /// BUSY reads high from now on and every command is ignored until [`Self::hw_reset`]
    /// (part of both init functions). Not in the board's factory program; the sequence is the
    /// panel datasheet's (p. 19) and Waveshare's `EPD_1IN54_V2_Sleep`.
    pub async fn deep_sleep(&mut self) -> Res<(), SPI> {
        self.wait_idle(Stage::Idle, self.t.short_ms).await?;
        self.command_data(cmd::DEEP_SLEEP, &[0x01]).await?;
        self.delay_ms(self.t.sleep_settle_ms).await;
        Ok(())
    }

    /// Drive RST, D/C low before the panel supply is switched off, so that no pin feeds the
    /// unpowered controller through its protection diodes. (CS and the SPI lines belong to the
    /// bus.)
    pub fn park_pins(&mut self) -> Res<(), SPI> {
        self.rst.set_low().map_err(|_| Error::Pin)?;
        self.dc.set_low().map_err(|_| Error::Pin)
    }
}

/// The parameters of the window commands (0x44, 0x45) and of the address counter (0x4E,
/// 0x4F) for a window: X in bytes, or in pixels on a part that counts them; a flipped glass's
/// rows counted from the end.
struct WindowBytes {
    x: [u8; 4],
    nx: usize,
    y: [u8; 4],
}

impl WindowBytes {
    fn new(spec: &Spec, w: Window) -> Self {
        let (x, nx) = if spec.x_pixels {
            let [a, b] = (w.xb0 * 8).to_le_bytes();
            let [c, d] = (w.xb1 * 8 + 7).to_le_bytes();
            ([a, b, c, d], 4)
        } else {
            ([w.xb0 as u8, w.xb1 as u8, 0, 0], 2)
        };
        let (ys, ye) = if spec.flip_y {
            let last = spec.glass.height - 1;
            (last - w.y0, last - w.y1)
        } else {
            (w.y0, w.y1)
        };
        let [a, b] = ys.to_le_bytes();
        let [c, d] = ye.to_le_bytes();
        Self {
            x,
            nx,
            y: [a, b, c, d],
        }
    }

    /// RAM X and Y range, X and Y counter.
    fn cmds(&self) -> [Cmd<'_>; 4] {
        [
            c(cmd::RAM_X_RANGE, &self.x[..self.nx]),
            c(cmd::RAM_Y_RANGE, &self.y),
            c(cmd::RAM_X_COUNTER, &self.x[..self.nx / 2]),
            c(cmd::RAM_Y_COUNTER, &self.y[..2]),
        ]
    }
}
