//! ES8311 mono audio codec (ADC for the analog microphone, DAC for the speaker amplifier).
//!
//! ## How it is used
//!
//! * I2C address 0x18 with CE low (0x19 high).
//! * The SoC is the I2S **master**: it supplies MCLK, BCLK and LRCK; the codec is a slave.
//! * **Clocking:** MCLK = 256 × fs (4.096 MHz at 16 kHz, 6.144 MHz at 24 kHz). That is the
//!   vendor's scheme (`board_cfg.txt`: `use_mclk: 1`; `es8311.c`:489–491 defaults `mclk_div` to
//!   256) and also what `esp-hal`'s I2S driver puts on the MCLK pin for 16-bit samples
//!   (`i2s/master/mod.rs`, `I2sClockDividers::new`: `mclk_multiple = 256`). With MCLK = 256 fs all
//!   internal dividers are 1; BCLK may be anything ≥ 32 fs because the codec is a slave.
//!   A board without an MCLK line clocks the codec from BCLK × 8 ([`Config::mclk_from_bclk`]),
//!   with BCLK = 32 fs.
//! * Format: I2S (Philips), 16-bit words. The frame is stereo; the codec takes the **left**
//!   slot for the DAC and puts the microphone into the left slot (optionally the DAC signal
//!   into the right slot as an echo reference, see [`Config::dac_reference_on_right`]).
//! * A board may switch the codec's analog supply and the amplifier: both are the caller's.
//!
//! ## Provenance
//!
//! Register values and their order follow Espressif's `esp_codec_dev` driver as shipped in
//! Waveshare's ESP32-S3-ePaper-1.54 repository (`02_Example/Arduino/08_Audio_Test/src/esp_codec_dev/device/es8311/
//! es8311.c`, Apache-2.0; line numbers below refer to it), which is what the factory program
//! runs (`port_codec.cpp`:44–54). The code is a re-implementation: fixed configuration, plain
//! register writes instead of read-modify-write, no floating point. `tests/es8311.rs` replays
//! the vendor's call sequence (`open`, `enable`, `set_fs`, gain, volume) into a register model
//! and checks that this driver leaves every register with the same value.
//!
//! ## Full duplex
//!
//! ADC and DAC run from the same clocks, so microphone and speaker work at the same time and
//! at the same rate (one rate for both directions: open the second direction at the rate of
//! the first, or resample). With [`Config::dac_reference_on_right`] the codec returns the DAC
//! signal in the right slot, sample-aligned with the microphone in the left slot: the
//! reference an acoustic echo canceller needs.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;

/// Register addresses (ES8311 datasheet; names as in `es8311_reg.h`).
pub mod reg {
    /// Reset and state machine: bit 7 `CSM_ON`, bit 6 master mode, bits 4..0 block resets.
    pub const RESET: u8 = 0x00;
    /// Clock manager 1: bit 7 MCLK from BCLK, bit 6 invert MCLK, bits 5..0 clock enables.
    pub const CLK1: u8 = 0x01;
    /// Clock manager 2: pre-divider (bits 7..5) and pre-multiplier (bits 4..3).
    pub const CLK2: u8 = 0x02;
    /// Clock manager 3: ADC speed mode and oversampling rate.
    pub const CLK3: u8 = 0x03;
    /// Clock manager 4: DAC oversampling rate.
    pub const CLK4: u8 = 0x04;
    /// Clock manager 5: ADC and DAC clock dividers.
    pub const CLK5: u8 = 0x05;
    /// Clock manager 6: BCLK invert (bit 5) and divider (master mode only).
    pub const CLK6: u8 = 0x06;
    /// Clock manager 7: LRCK divider high bits (master mode only).
    pub const CLK7: u8 = 0x07;
    /// Clock manager 8: LRCK divider low byte.
    pub const CLK8: u8 = 0x08;
    /// Serial port in (DAC): bit 6 mute, bits 4..2 word length (3 = 16 bit), bits 1..0 format.
    pub const SDP_IN: u8 = 0x09;
    /// Serial port out (ADC): same layout as [`SDP_IN`].
    pub const SDP_OUT: u8 = 0x0A;
    /// System: power-up timing.
    pub const SYS_0B: u8 = 0x0B;
    /// System: power-up timing.
    pub const SYS_0C: u8 = 0x0C;
    /// System: analog power (0x01 = everything up, VMID in normal mode).
    pub const SYS_0D: u8 = 0x0D;
    /// System: PGA and ADC modulator power (0x02 = up).
    pub const SYS_0E: u8 = 0x0E;
    /// System: bias.
    pub const SYS_10: u8 = 0x10;
    /// System: bias.
    pub const SYS_11: u8 = 0x11;
    /// System: DAC power (0x00 = up, 0x02 = down).
    pub const SYS_12: u8 = 0x12;
    /// System: output drive (0x10 = headphone/line driver on).
    pub const SYS_13: u8 = 0x13;
    /// System: bit 6 digital microphone, bit 4 analog input MIC1P/MIC1N, bits 3..0 PGA gain in
    /// 3 dB steps (0..=10).
    pub const SYS_14: u8 = 0x14;
    /// ADC: ramp rate.
    pub const ADC_15: u8 = 0x15;
    /// ADC: digital gain scale in 6 dB steps (bits 2..0).
    pub const ADC_16: u8 = 0x16;
    /// ADC: volume, 0.5 dB per step, 0xBF = 0 dB.
    pub const ADC_17: u8 = 0x17;
    /// ADC: automute / high-pass filter stage 1.
    pub const ADC_1B: u8 = 0x1B;
    /// ADC: equaliser bypass, high-pass filter stage 2.
    pub const ADC_1C: u8 = 0x1C;
    /// DAC: mute (bits 6 and 5).
    pub const DAC_31: u8 = 0x31;
    /// DAC: volume, 0.5 dB per step, 0x00 = −95.5 dB, 0xBF = 0 dB, 0xFF = +32 dB.
    pub const DAC_32: u8 = 0x32;
    /// DAC: ramp rate, equaliser bypass (0x08).
    pub const DAC_37: u8 = 0x37;
    /// GPIO: bit 3 I2C noise filter, bits 6..4 what the ADC data pin carries (0x50 = ADC left,
    /// DAC right).
    pub const GPIO_44: u8 = 0x44;
    /// General purpose control.
    pub const GP_45: u8 = 0x45;
    /// Chip ID 1 (reads 0x83).
    pub const CHIP_ID1: u8 = 0xFD;
    /// Chip ID 2 (reads 0x11).
    pub const CHIP_ID2: u8 = 0xFE;
    /// Chip version.
    pub const CHIP_VER: u8 = 0xFF;
}

/// DAC / ADC volume register value for 0 dB.
pub const VOLUME_0DB: u8 = 0xBF;

/// Sample rates with a clock setting for MCLK = 256 × fs (`es8311.c`:41–142, the rows whose
/// `mclk` is 256 × `rate`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleRate {
    /// 8 kHz (MCLK 2.048 MHz).
    Hz8000,
    /// 16 kHz (MCLK 4.096 MHz): wake word, dictation, the acoustic WiFi set-up.
    Hz16000,
    /// 24 kHz (MCLK 6.144 MHz): voice calls.
    Hz24000,
    /// 32 kHz (MCLK 8.192 MHz).
    Hz32000,
    /// 48 kHz (MCLK 12.288 MHz).
    Hz48000,
}

impl SampleRate {
    /// The rate in hertz.
    pub const fn hz(self) -> u32 {
        match self {
            SampleRate::Hz8000 => 8_000,
            SampleRate::Hz16000 => 16_000,
            SampleRate::Hz24000 => 24_000,
            SampleRate::Hz32000 => 32_000,
            SampleRate::Hz48000 => 48_000,
        }
    }

    /// From hertz.
    pub const fn from_hz(hz: u32) -> Option<Self> {
        Some(match hz {
            8_000 => SampleRate::Hz8000,
            16_000 => SampleRate::Hz16000,
            24_000 => SampleRate::Hz24000,
            32_000 => SampleRate::Hz32000,
            48_000 => SampleRate::Hz48000,
            _ => return None,
        })
    }

    /// The MCLK frequency the codec expects: 256 × fs.
    pub const fn mclk_hz(self) -> u32 {
        self.hz() * 256
    }

    /// DAC oversampling register value: 0x20 up to 16 kHz, 0x10 above (the `dac_osr` column of
    /// the vendor's table; every other coefficient is identical for MCLK = 256 fs).
    const fn dac_osr(self) -> u8 {
        match self {
            SampleRate::Hz8000 | SampleRate::Hz16000 => 0x20,
            _ => 0x10,
        }
    }
}

/// Codec configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Analog microphone amplifier (PGA) gain in dB: 0..=30 in 3 dB steps (rounded down).
    /// The vendor uses 30 (`es8311.c`:312, register 0x14 = 0x1A).
    pub mic_pga_db: u8,
    /// Digital ADC gain in dB: 0..=42 in 6 dB steps (rounded down). The factory program asks
    /// for 45 dB → 42 (`port_codec.cpp`:53, `es8311.c`:362–389); the codec library's own default
    /// is 30 dB → 30 (`codec_init.c`:539). 42 dB on top of a 30 dB PGA clips on speech close to
    /// the microphone, so this crate starts at 24 dB.
    pub adc_gain_db: u8,
    /// DAC volume in half decibels relative to 0 dB (`-10` = −5 dB); range −191..=64.
    pub dac_volume_half_db: i16,
    /// Put the DAC signal into the right slot of the ADC output (register 0x44 = 0x58, as the
    /// vendor does: `es8311.c`:548–550) instead of the microphone in both slots (0x08).
    pub dac_reference_on_right: bool,
    /// Reset the chip to its defaults first (0x1F, 20 ms, 0x00 into register 0x00), as
    /// Espressif's stand-alone `es8311` component does. Makes the bring-up independent of what
    /// ran before a warm restart.
    pub reset_first: bool,
    /// The board has no MCLK line: the internal master clock is BCLK × 8 (register 0x01 bit 7,
    /// register 0x02 pre-multiplier 8), as the vendor's driver sets up without `use_mclk`
    /// (`es8311.c`:274–279, 445–451). BCLK must then be 32 × fs: 16-bit stereo frames.
    pub mclk_from_bclk: bool,
}

impl Config {
    /// A starting point.
    pub const DEFAULT: Config = Config {
        mic_pga_db: 30,
        adc_gain_db: 24,
        dac_volume_half_db: -10,
        dac_reference_on_right: false,
        reset_first: true,
        mclk_from_bclk: false,
    };

    /// Exactly what the vendor's factory program ends up with (`port_codec.cpp`:44–54).
    pub const VENDOR: Config = Config {
        mic_pga_db: 30,
        adc_gain_db: 42,
        // esp_codec_dev_set_out_vol(100) with pa_gain 6 dB and the library's default 3.3 V DAC /
        // 5 V amplifier supply: 0 dB − (20·log10(3.3/5) + 6 dB) ≈ −2.4 dB → about 0xBA. Computed
        // by hand from the library's formula, not checked against a register dump.
        dac_volume_half_db: -5,
        dac_reference_on_right: true,
        reset_first: false,
        mclk_from_bclk: false,
    };
}

impl Default for Config {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Codec failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    /// The I2C bus failed (no acknowledge: is the audio supply on?).
    I2c(E),
    /// The chip ID registers do not read 0x83 0x11.
    WrongChip {
        /// Register 0xFD.
        id1: u8,
        /// Register 0xFE.
        id2: u8,
    },
}

impl<E: core::fmt::Debug> core::fmt::Display for Error<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::I2c(e) => write!(f, "ES8311 I2C error: {e:?}"),
            Error::WrongChip { id1, id2 } => write!(f, "not an ES8311: id {id1:02x} {id2:02x}"),
        }
    }
}

impl<E: core::fmt::Debug> core::error::Error for Error<E> {}

/// Register value for a DAC or ADC volume given in half decibels relative to 0 dB.
pub const fn volume_reg(half_db: i16) -> u8 {
    let v = VOLUME_0DB as i16 + half_db;
    if v < 0 {
        0
    } else if v > 0xFF {
        0xFF
    } else {
        v as u8
    }
}

/// Map a 0..=100 volume setting to DAC half-decibels: 0 is silence (mute), 1..=100 spans
/// `floor_half_db ..= max_half_db` linearly in dB.
pub const fn percent_to_half_db(percent: u8, floor_half_db: i16, max_half_db: i16) -> Option<i16> {
    if percent == 0 {
        return None;
    }
    let p = if percent > 100 {
        100i32
    } else {
        percent as i32
    };
    let span = (max_half_db - floor_half_db) as i32;
    Some((floor_half_db as i32 + span * (p - 1) / 99) as i16)
}

const fn pga_reg(db: u8) -> u8 {
    // bit 4: analog input MIC1P/MIC1N selected; bits 3..0: gain / 3 dB, at most 10
    let steps = if db >= 30 { 10 } else { db / 3 };
    0x10 | steps
}

const fn adc_scale_reg(db: u8) -> u8 {
    // es8311.c:362-389 writes the bare step number (0..=7)
    if db >= 42 {
        7
    } else {
        db / 6
    }
}

/// The codec on its I2C bus.
pub struct Es8311<I2C> {
    i2c: I2C,
    addr: u8,
    cfg: Config,
    rate: SampleRate,
    started: bool,
    dac_muted: bool,
}

impl<I2C: I2c> Es8311<I2C> {
    /// Take the bus. Nothing is sent.
    pub fn new(i2c: I2C, addr: u8, cfg: Config) -> Self {
        Self {
            i2c,
            addr,
            cfg,
            rate: SampleRate::Hz16000,
            started: false,
            dac_muted: false,
        }
    }

    /// Give the bus back.
    pub fn release(self) -> I2C {
        self.i2c
    }

    /// The configuration in use.
    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// The sample rate the clock registers are set for.
    pub fn sample_rate(&self) -> SampleRate {
        self.rate
    }

    /// Whether [`Self::start`] has run (and [`Self::power_down`] has not).
    pub fn is_started(&self) -> bool {
        self.started
    }

    /// Write one register.
    pub async fn write(&mut self, reg: u8, value: u8) -> Result<(), Error<I2C::Error>> {
        self.i2c
            .write(self.addr, &[reg, value])
            .await
            .map_err(Error::I2c)
    }

    /// Read one register.
    pub async fn read(&mut self, reg: u8) -> Result<u8, Error<I2C::Error>> {
        let mut v = [0u8];
        self.i2c
            .write_read(self.addr, &[reg], &mut v)
            .await
            .map_err(Error::I2c)?;
        Ok(v[0])
    }

    /// Check the chip ID (0x83, 0x11); returns the version register.
    pub async fn probe(&mut self) -> Result<u8, Error<I2C::Error>> {
        let id1 = self.read(reg::CHIP_ID1).await?;
        let id2 = self.read(reg::CHIP_ID2).await?;
        if (id1, id2) != (0x83, 0x11) {
            return Err(Error::WrongChip { id1, id2 });
        }
        self.read(reg::CHIP_VER).await
    }

    async fn write_all(&mut self, writes: &[(u8, u8)]) -> Result<(), Error<I2C::Error>> {
        for &(r, v) in writes {
            self.write(r, v).await?;
        }
        Ok(())
    }

    /// Bring the codec up for `rate`, 16-bit I2S, slave, MCLK = 256 × fs from the MCLK pin, ADC
    /// and DAC both running. MCLK should already be running (start the I2S peripheral first);
    /// the codec's analog supply must have been on for a few milliseconds. The amplifier is
    /// the caller's: enable it after this returns.
    ///
    /// The steps are the vendor's `es8311_open` (`es8311.c`:481–560), `es8311_start` (261–328)
    /// and `es8311_set_fs` (576–586), then microphone gain and DAC volume.
    pub async fn init<D: DelayNs>(
        &mut self,
        rate: SampleRate,
        delay: &mut D,
    ) -> Result<(), Error<I2C::Error>> {
        if self.cfg.reset_first {
            self.write(reg::RESET, 0x1F).await?;
            delay.delay_ms(20).await;
            self.write(reg::RESET, 0x00).await?;
        }
        // --- open (es8311.c:495-553) ---
        // "Enhance ES8311 I2C noise immunity"; written twice because the first write after
        // power-up is occasionally lost (es8311.c:495-498)
        self.write(reg::GPIO_44, 0x08).await?;
        self.write(reg::GPIO_44, 0x08).await?;
        self.write_all(&[
            (reg::CLK1, 0x30),
            (reg::CLK2, 0x00),
            (reg::CLK3, 0x10),
            (reg::ADC_16, 0x24),
            (reg::CLK4, 0x10),
            (reg::CLK5, 0x00),
            (reg::SYS_0B, 0x00),
            (reg::SYS_0C, 0x00),
            (reg::SYS_10, 0x1F),
            (reg::SYS_11, 0x7F),
            // state machine on, slave mode (bit 6 clear)
            (reg::RESET, 0x80),
            // all clocks on, MCLK from the MCLK pin (or BCLK), not inverted
            (reg::CLK1, self.clk1()),
            // BCLK not inverted; divider value is the power-on one (unused in slave mode)
            (reg::CLK6, 0x03),
            (reg::SYS_13, 0x10),
            (reg::ADC_1B, 0x0A),
            (reg::ADC_1C, 0x6A),
        ])
        .await?;
        self.write(reg::GPIO_44, self.gpio44()).await?;
        // --- sample format and clocks (es8311.c:205-230, 168-203, 409-479) ---
        self.write_clock(rate).await?;
        // --- start (es8311.c:261-328) ---
        self.start().await?;
        // --- gains (es8311.c:347-390) ---
        self.write(reg::ADC_16, adc_scale_reg(self.cfg.adc_gain_db))
            .await?;
        self.write(reg::DAC_32, volume_reg(self.cfg.dac_volume_half_db))
            .await?;
        Ok(())
    }

    /// Clock manager 1: every clock on; bit 7 takes the master clock from BCLK.
    fn clk1(&self) -> u8 {
        if self.cfg.mclk_from_bclk {
            0xBF
        } else {
            0x3F
        }
    }

    /// Clock manager 2: pre-divider 1, pre-multiplier 1 (from BCLK: 8).
    fn clk2(&self) -> u8 {
        if self.cfg.mclk_from_bclk {
            3 << 3
        } else {
            0x00
        }
    }

    fn gpio44(&self) -> u8 {
        if self.cfg.dac_reference_on_right {
            0x58
        } else {
            0x08
        }
    }

    async fn write_clock(&mut self, rate: SampleRate) -> Result<(), Error<I2C::Error>> {
        self.write_all(&[
            // 16-bit words, I2S format, not muted (bit 6)
            (reg::SDP_IN, 0x0C),
            (reg::SDP_OUT, 0x0C),
            // pre-divider 1, pre-multiplier 1 (8 from BCLK)
            (reg::CLK2, self.clk2()),
            // ADC and DAC clock dividers 1
            (reg::CLK5, 0x00),
            // single speed, ADC oversampling 16
            (reg::CLK3, 0x10),
            (reg::CLK4, rate.dac_osr()),
            // LRCK divider 256 and BCLK divider 4: only used in master mode, written for
            // parity with the vendor
            (reg::CLK7, 0x00),
            (reg::CLK8, 0xFF),
            (reg::CLK6, 0x03),
        ])
        .await?;
        self.rate = rate;
        Ok(())
    }

    /// Change the sample rate while running. Stop the I2S streams first, switch the I2S clock,
    /// call this, restart the streams.
    pub async fn set_sample_rate(&mut self, rate: SampleRate) -> Result<(), Error<I2C::Error>> {
        self.write_clock(rate).await
    }

    /// Power the converters up (`es8311_start`, `es8311.c`:261–328). Part of [`Self::init`]; on
    /// its own it undoes [`Self::power_down`] without repeating the static set-up — but the
    /// sample format registers are reset by a power-down, so prefer `init` after one.
    pub async fn start(&mut self) -> Result<(), Error<I2C::Error>> {
        let pga = pga_reg(self.cfg.mic_pga_db);
        self.write_all(&[
            (reg::RESET, 0x80),
            (reg::CLK1, self.clk1()),
            (reg::SDP_IN, 0x0C),
            (reg::SDP_OUT, 0x0C),
            // ADC volume 0 dB
            (reg::ADC_17, VOLUME_0DB),
            // PGA and ADC modulator on
            (reg::SYS_0E, 0x02),
            // DAC on
            (reg::SYS_12, 0x00),
            // analog microphone on MIC1P/MIC1N, PGA gain
            (reg::SYS_14, pga),
            // analog blocks up, VMID normal
            (reg::SYS_0D, 0x01),
            (reg::ADC_15, 0x40),
            // DAC equaliser bypassed
            (reg::DAC_37, 0x08),
            (reg::GP_45, 0x00),
        ])
        .await?;
        self.started = true;
        self.dac_muted = false;
        Ok(())
    }

    /// Analog microphone gain in dB (0..=30, 3 dB steps).
    pub async fn set_mic_pga_db(&mut self, db: u8) -> Result<(), Error<I2C::Error>> {
        self.cfg.mic_pga_db = db.min(30) / 3 * 3;
        self.write(reg::SYS_14, pga_reg(db)).await
    }

    /// Digital microphone gain in dB (0..=42, 6 dB steps).
    pub async fn set_adc_gain_db(&mut self, db: u8) -> Result<(), Error<I2C::Error>> {
        self.cfg.adc_gain_db = db.min(42) / 6 * 6;
        self.write(reg::ADC_16, adc_scale_reg(db)).await
    }

    /// DAC volume in half decibels relative to 0 dB (clamped to −95.5..+32 dB).
    pub async fn set_dac_volume_half_db(&mut self, half_db: i16) -> Result<(), Error<I2C::Error>> {
        self.cfg.dac_volume_half_db = half_db;
        self.write(reg::DAC_32, volume_reg(half_db)).await
    }

    /// Volume 0..=100: 0 mutes the DAC, 1..=100 covers −40 dB..=`max_half_db` linearly in dB.
    pub async fn set_volume_percent(
        &mut self,
        percent: u8,
        max_half_db: i16,
    ) -> Result<(), Error<I2C::Error>> {
        match percent_to_half_db(percent, -80, max_half_db) {
            None => self.set_dac_mute(true).await,
            Some(h) => {
                self.set_dac_volume_half_db(h).await?;
                if self.dac_muted {
                    self.set_dac_mute(false).await?;
                }
                Ok(())
            }
        }
    }

    /// Mute or unmute the DAC (register 0x31 bits 6 and 5, `es8311.c`:330–345). The amplifier
    /// keeps running; for silence without hiss switch the amplifier off as well.
    pub async fn set_dac_mute(&mut self, mute: bool) -> Result<(), Error<I2C::Error>> {
        self.write(reg::DAC_31, if mute { 0x60 } else { 0x00 })
            .await?;
        self.dac_muted = mute;
        Ok(())
    }

    /// Mute or unmute the microphone at the serial port (register 0x0A bit 6): the I2S frames
    /// keep coming, filled with zeros. Useful as a crude echo gate while the speaker plays.
    pub async fn set_mic_mute(&mut self, mute: bool) -> Result<(), Error<I2C::Error>> {
        self.write(reg::SDP_OUT, if mute { 0x4C } else { 0x0C })
            .await
    }

    /// Power the codec down (`es8311_suspend`, `es8311.c`:241–259): volumes to zero, converters
    /// and analog blocks off, digital reset, clocks off. Disable the amplifier
    /// **before** this to avoid a pop. The registers keep their values only partly: run
    /// [`Self::init`] to use the codec again.
    pub async fn power_down(&mut self) -> Result<(), Error<I2C::Error>> {
        self.write_all(&[
            (reg::DAC_32, 0x00),
            (reg::ADC_17, 0x00),
            (reg::SYS_0E, 0xFF),
            (reg::SYS_12, 0x02),
            (reg::SYS_14, 0x00),
            (reg::SYS_0D, 0xFA),
            (reg::ADC_15, 0x00),
            (reg::CLK2, 0x10),
            (reg::RESET, 0x00),
            (reg::RESET, 0x1F),
            (reg::CLK1, 0x30),
            (reg::CLK1, 0x00),
            (reg::GP_45, 0x00),
            (reg::SYS_0D, 0xFC),
            (reg::CLK2, 0x00),
        ])
        .await?;
        self.started = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_mapping() {
        assert_eq!(volume_reg(0), 0xBF);
        assert_eq!(volume_reg(-5), 0xBA);
        assert_eq!(volume_reg(64), 0xFF);
        assert_eq!(volume_reg(1000), 0xFF);
        assert_eq!(volume_reg(-191), 0x00);
        assert_eq!(volume_reg(-1000), 0x00);
        assert_eq!(percent_to_half_db(0, -80, 0), None);
        assert_eq!(percent_to_half_db(1, -80, 0), Some(-80));
        assert_eq!(percent_to_half_db(100, -80, 0), Some(0));
        assert_eq!(percent_to_half_db(200, -80, -10), Some(-10));
        let mut last = i16::MIN;
        for p in 1..=100 {
            let h = percent_to_half_db(p, -80, 0).unwrap();
            assert!(h >= last);
            last = h;
        }
    }

    #[test]
    fn gain_registers() {
        assert_eq!(pga_reg(30), 0x1A);
        assert_eq!(pga_reg(99), 0x1A);
        assert_eq!(pga_reg(0), 0x10);
        assert_eq!(pga_reg(8), 0x12);
        assert_eq!(adc_scale_reg(0), 0);
        assert_eq!(adc_scale_reg(24), 4);
        assert_eq!(adc_scale_reg(45), 7);
        assert_eq!(adc_scale_reg(41), 6);
    }

    #[test]
    fn rates() {
        for hz in [8_000, 16_000, 24_000, 32_000, 48_000] {
            let r = SampleRate::from_hz(hz).unwrap();
            assert_eq!(r.hz(), hz);
            assert_eq!(r.mclk_hz(), hz * 256);
        }
        assert_eq!(SampleRate::from_hz(44_100), None);
        assert_eq!(SampleRate::Hz16000.dac_osr(), 0x20);
        assert_eq!(SampleRate::Hz24000.dac_osr(), 0x10);
    }
}
