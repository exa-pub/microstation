//! Power switches of the board: the battery latch and the three load switches.
//!
//! | Signal | GPIO | Active | What it switches | Idle state (pin floating) |
//! | --- | --- | --- | --- | --- |
//! | `BAT_Control` | 17 | high | keeps Q4 (battery → VSYS) on | off: the board runs only while PWR is held or USB is plugged |
//! | `EPD3V3_EN` | 6 | **low** | Q2: 3V3 → panel | off (R71 pulls the gate up) |
//! | `PA_EN` | 42 | **low** | Q6: 3V3 → codec analog supply and amplifier supply | off (R73) |
//! | `PA_CTRL` | 46 | high | NS4150B amplifier enable | off (R69 pulls down) |
//!
//! Polarity source: vendor `port_power.cpp`:17–39; the amplifier pin is `pa: 46` in
//! `board_cfg.txt` (not "reverted": `es8311.c`:401–406 drives it high to enable). Schematic:
//! blocks "VBAT", "e-Paper&Touch", "Codec" and "PA&SPEAKER&MIC".
//!
//! ## The battery latch
//!
//! On battery the board is off until PWR is pressed: the key turns Q4 on directly. The firmware
//! has to take over by driving `BAT_Control` high as early as it can ([`Rails::hold`]) — the
//! vendor does it first thing (`user_app.cpp`:52–55). To switch off, drive it low
//! ([`Rails::release_hold`]): the supply collapses as soon as the key is up. With USB plugged
//! in, VSYS is fed from VBUS through D4 and the latch has no effect: "off" then has to be a
//! deep sleep of the chip.
//!
//! Recommended order when switching off (see [`shutdown`]): amplifier off → codec down → audio
//! rail off → panel asleep and its pins low → panel rail off → latch released.

use embedded_hal::digital::OutputPin;

/// The four power outputs. Any of them can be left out with [`NoPin`].
pub struct Rails<HOLD, EPD, AUD, PA> {
    hold: HOLD,
    epd_n: EPD,
    audio_n: AUD,
    pa: PA,
}

/// A pin that is not there (accepts every level).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoPin;

impl embedded_hal::digital::ErrorType for NoPin {
    type Error = core::convert::Infallible;
}

impl OutputPin for NoPin {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// A power pin could not be driven.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinError;

impl core::fmt::Display for PinError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("power pin error")
    }
}

impl core::error::Error for PinError {}

impl<HOLD, EPD, AUD, PA> Rails<HOLD, EPD, AUD, PA>
where
    HOLD: OutputPin,
    EPD: OutputPin,
    AUD: OutputPin,
    PA: OutputPin,
{
    /// Take the pins: `hold` = GPIO17, `epd_n` = GPIO6, `audio_n` = GPIO42, `pa` = GPIO46.
    ///
    /// Create the pin drivers with these **initial levels** so that nothing glitches: hold
    /// **high**, `epd_n` **high** (panel off), `audio_n` **high** (audio off), `pa` **low**.
    /// Nothing is driven here.
    pub fn new(hold: HOLD, epd_n: EPD, audio_n: AUD, pa: PA) -> Self {
        Self {
            hold,
            epd_n,
            audio_n,
            pa,
        }
    }

    /// Keep the battery connected (GPIO17 high). Call first thing after start.
    pub fn hold(&mut self) -> Result<(), PinError> {
        self.hold.set_high().map_err(|_| PinError)
    }

    /// Let go of the battery (GPIO17 low): the board loses power when PWR is up and USB is
    /// unplugged.
    pub fn release_hold(&mut self) -> Result<(), PinError> {
        self.hold.set_low().map_err(|_| PinError)
    }

    /// Panel supply on (GPIO6 low). Give the controller ≥ 10 ms before the reset pulse (the
    /// driver's reset sequence starts with 50 ms of RST high, which covers it).
    pub fn panel_on(&mut self) -> Result<(), PinError> {
        self.epd_n.set_low().map_err(|_| PinError)
    }

    /// Panel supply off (GPIO6 high). The picture stays. Put the controller to sleep and park
    /// its pins first ([`crate::panel::Panel::prepare_power_cut`]).
    pub fn panel_off(&mut self) -> Result<(), PinError> {
        self.epd_n.set_high().map_err(|_| PinError)
    }

    /// Codec analog supply and amplifier supply on (GPIO42 low). Wait ≈ 10 ms before talking
    /// to the codec.
    pub fn audio_on(&mut self) -> Result<(), PinError> {
        self.audio_n.set_low().map_err(|_| PinError)
    }

    /// Audio supplies off (GPIO42 high). Switch the amplifier off first.
    pub fn audio_off(&mut self) -> Result<(), PinError> {
        self.audio_n.set_high().map_err(|_| PinError)
    }

    /// Amplifier on (GPIO46 high). Do it after the codec is initialised and the DAC is running
    /// (a few milliseconds of silence first avoid the pop).
    pub fn amplifier_on(&mut self) -> Result<(), PinError> {
        self.pa.set_high().map_err(|_| PinError)
    }

    /// Amplifier off (GPIO46 low): the speaker is silent and the NS4150B draws microamps.
    pub fn amplifier_off(&mut self) -> Result<(), PinError> {
        self.pa.set_low().map_err(|_| PinError)
    }

    /// Give the pins back.
    pub fn release(self) -> (HOLD, EPD, AUD, PA) {
        (self.hold, self.epd_n, self.audio_n, self.pa)
    }
}

/// The steps of an orderly switch-off, in order. The firmware walks through them; the ones
/// that involve a driver are its job (this crate cannot know which drivers are alive).
pub mod shutdown {
    /// One step.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Step {
        /// Show the final picture ("Powered off", or blank) with a **full** refresh.
        FinalPicture,
        /// `Rails::amplifier_off`.
        AmplifierOff,
        /// `Es8311::power_down`, stop I2S.
        CodecDown,
        /// `Rails::audio_off`.
        AudioRailOff,
        /// `Panel::prepare_power_cut` (deep sleep, RST and D/C low), SPI pins low.
        PanelSleep,
        /// `Rails::panel_off`.
        PanelRailOff,
        /// `Rails::release_hold`.
        ReleaseHold,
        /// Wait for PWR to be released (the supply collapses then). If the chip is still
        /// running a second later, USB is powering it: enter deep sleep with wake-up on
        /// GPIO18 (and GPIO0) low.
        WaitOrDeepSleep,
    }

    /// The order.
    pub const ORDER: [Step; 8] = [
        Step::FinalPicture,
        Step::AmplifierOff,
        Step::CodecDown,
        Step::AudioRailOff,
        Step::PanelSleep,
        Step::PanelRailOff,
        Step::ReleaseHold,
        Step::WaitOrDeepSleep,
    ];
}
