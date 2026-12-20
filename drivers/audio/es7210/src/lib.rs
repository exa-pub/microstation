//! ES7210 four-channel microphone ADC.
//!
//! ## How it is used
//!
//! * I2C address 0x40..=0x43 by its AD1/AD0 straps ([`ADDR`] with both low).
//! * The SoC is the I2S **master**: MCLK, BCLK and LRCK come from it; the ADC is a slave and
//!   drives SDOUT1 (and SDOUT2). Words are 16 bits, Philips I2S framing.
//! * **Inputs.** Four analog inputs MIC1..MIC4, each a microphone or, on many boards, the
//!   speaker's signal wired back as an echo reference (usually MIC3, sometimes MIC4). The
//!   driver does not care which is which: the caller says which inputs convert and at which
//!   gain ([`Config`]); a reference input usually wants a much lower gain than a microphone.
//! * **Slots** ([`slot`]). Standard I2S: MIC1 left and MIC2 right on SDOUT1, MIC3 and MIC4 on
//!   SDOUT2. TDM ([`Config::tdm`]): all four on SDOUT1 in the order MIC1, MIC3, MIC2, MIC4. A
//!   board that wires only SDOUT1 to the SoC needs TDM to get MIC3 or MIC4.
//! * **Clocking** ([`clock_regs`]): the ADC runs its converters at 512 × fs, made from MCLK by
//!   a doubler and a divider; any MCLK of a multiple of 256 × fs works (esp-hal's I2S gives
//!   256 × fs for 16-bit samples).
//!
//! ## Provenance
//!
//! Register values and their order follow Espressif's `esp_codec_dev` driver
//! (`device/es7210/es7210.c`, Apache-2.0: `es7210_open`, `es7210_set_fs`, `es7210_enable`, in
//! slave mode), which is what the ESP32-S3-BOX family and the xiaozhi firmware run; the clock
//! values are the rows of its `coeff_div` table (shared with esp-bsp's `es7210.c`) whose MCLK
//! is a multiple of 256 × fs. The code is a re-implementation: fixed format, plain writes where
//! the vendor reads and modifies registers the reset has just set. `tests/es7210.rs` replays
//! the vendor's calls into a register model and checks that this driver leaves every
//! register with the same value. The TDM slot order is xiaozhi's (`box_audio_codec.cc`: "the
//! TDM slot order (MIC1, MIC3, MIC2, MIC4)"), which m5emu's model follows.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

use embedded_hal_async::i2c::I2c;

/// I2C address with AD1 and AD0 low (0x41, 0x42, 0x43 by the straps).
pub const ADDR: u8 = 0x40;

/// Register addresses (names as in `es7210_reg.h`).
pub mod reg {
    /// Reset and state machine: 0xFF resets, 0x41 runs (bits 5..4 hold the digital part in reset).
    pub const RESET: u8 = 0x00;
    /// Clock gates: bits 0, 1, 3 for ADC1/2, bits 0, 2, 4 for ADC3/4 (set = off).
    pub const CLOCK_OFF: u8 = 0x01;
    /// Main clock: bit 7 DLL bypass, bit 6 doubler, bits 4..0 ADC clock divider.
    pub const MAINCLK: u8 = 0x02;
    /// MCLK source (bit 7: the doubler instead of the MCLK pin; master mode only).
    pub const MASTER_CLK: u8 = 0x03;
    /// LRCK divider, high bits (master mode only).
    pub const LRCK_DIVH: u8 = 0x04;
    /// LRCK divider, low byte (master mode only).
    pub const LRCK_DIVL: u8 = 0x05;
    /// Power-down: bit 2 DLL, bits 1..0 pad pulls.
    pub const POWER_DOWN: u8 = 0x06;
    /// ADC oversampling.
    pub const OSR: u8 = 0x07;
    /// Mode: bit 0 master.
    pub const MODE_CONFIG: u8 = 0x08;
    /// Chip state cycle.
    pub const TIME_CONTROL0: u8 = 0x09;
    /// Power-on state cycle.
    pub const TIME_CONTROL1: u8 = 0x0A;
    /// Serial port 1: bits 7..5 word length (011 = 16 bits), bits 1..0 format (00 = I2S).
    pub const SDP_INTERFACE1: u8 = 0x11;
    /// Serial port 2: bit 1 TDM (1 × fs, I2S framing).
    pub const SDP_INTERFACE2: u8 = 0x12;
    /// ADC3/ADC4 mute: bits 1..0.
    pub const ADC34_MUTE: u8 = 0x14;
    /// ADC1/ADC2 mute: bits 1..0.
    pub const ADC12_MUTE: u8 = 0x15;
    /// ADC3/4 high-pass filter.
    pub const ADC34_HPF2: u8 = 0x20;
    /// ADC3/4 high-pass filter.
    pub const ADC34_HPF1: u8 = 0x21;
    /// ADC1/2 high-pass filter.
    pub const ADC12_HPF1: u8 = 0x22;
    /// ADC1/2 high-pass filter.
    pub const ADC12_HPF2: u8 = 0x23;
    /// Analog power and VMID.
    pub const ANALOG: u8 = 0x40;
    /// MIC1/2 bias voltage (0x70 = 2.87 V).
    pub const MIC12_BIAS: u8 = 0x41;
    /// MIC3/4 bias voltage.
    pub const MIC34_BIAS: u8 = 0x42;
    /// MIC1 gain: bit 4 PGA on, bits 3..0 gain (see [`super::gain_code`]); MIC2..MIC4 follow.
    pub const MIC1_GAIN: u8 = 0x43;
    /// MIC1 power (0x08 on, 0xFF off); MIC2..MIC4 follow.
    pub const MIC1_POWER: u8 = 0x47;
    /// MIC1/2 bias, ADC and PGA power (0x00 on, 0xFF off).
    pub const MIC12_POWER: u8 = 0x4B;
    /// MIC3/4 bias, ADC and PGA power.
    pub const MIC34_POWER: u8 = 0x4C;
}

/// Input bit masks for [`Config::inputs`].
pub const MIC1: u8 = 1 << 0;
/// MIC2.
pub const MIC2: u8 = 1 << 1;
/// MIC3 (where most boards wire the speaker's signal).
pub const MIC3: u8 = 1 << 2;
/// MIC4.
pub const MIC4: u8 = 1 << 3;

/// ADC configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// The inputs that convert: [`MIC1`] | [`MIC2`] | [`MIC3`] | [`MIC4`]; the others are off
    /// and their slots carry zeros.
    pub inputs: u8,
    /// PGA gain of MIC1..MIC4 in dB (see [`gain_code`]).
    pub gain_db: [u8; 4],
    /// All four ADCs on SDOUT1 in four slots (else standard I2S, see [`slot`]).
    pub tdm: bool,
    /// MCLK as a multiple of fs (a multiple of 256, see [`clock_regs`]).
    pub mclk_ratio: u16,
}

impl Config {
    /// Two microphones on MIC1 and MIC2 at 30 dB (the vendor's default gain), standard I2S,
    /// MCLK = 256 fs.
    pub const DEFAULT: Config = Config {
        inputs: MIC1 | MIC2,
        gain_db: [30; 4],
        tdm: false,
        mclk_ratio: 256,
    };
}

impl Default for Config {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// ADC failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    /// The I2C bus failed (no acknowledge: is the ADC's supply on, the address strapped so?).
    I2c(E),
    /// No input selected, or an MCLK ratio the clock tree cannot divide down.
    Config,
}

impl<E: core::fmt::Debug> core::fmt::Display for Error<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::I2c(e) => write!(f, "ES7210 I2C error: {e:?}"),
            Error::Config => write!(f, "ES7210: no input, or an MCLK ratio it cannot use"),
        }
    }
}

impl<E: core::fmt::Debug> core::error::Error for Error<E> {}

/// The gain register's low nibble for `db`: 0..=33 dB in 3 dB steps, then 34.5, 36 and
/// 37.5 dB; the highest step at or below `db + 0.5` (34 → 34.5, 37 → 37.5).
pub const fn gain_code(db: u8) -> u8 {
    match db {
        0..=32 => db / 3,
        33 => 11,
        34 | 35 => 12,
        36 => 13,
        _ => 14,
    }
}

/// `MAINCLK` and `OSR` for MCLK = `ratio` × fs: the converters run at 512 × fs, so a ratio of
/// an odd multiple of 256 goes through the doubler, the rest is divided down (the DLL
/// bypassed). Single speed: rates up to 48 kHz. `None`: not a multiple of 256, or more than
/// the divider takes.
pub const fn clock_regs(ratio: u16) -> Option<(u8, u8)> {
    if ratio == 0 || !ratio.is_multiple_of(256) {
        return None;
    }
    let (doubler, div) = if ratio.is_multiple_of(512) {
        (0x00, ratio / 512)
    } else {
        (0x40, ratio / 256)
    };
    if div > 0x1F {
        return None;
    }
    Some((0x80 | doubler | div as u8, 0x20))
}

/// The slot of SDOUT1 that carries input `mic` (1..=4): in TDM MIC1, MIC3, MIC2, MIC4 are slots
/// 0..3; in standard I2S MIC1 is the left slot (0) and MIC2 the right (1), while MIC3 and MIC4
/// are on SDOUT2 (`None`).
pub const fn slot(mic: u8, tdm: bool) -> Option<u8> {
    match (mic, tdm) {
        (1, _) => Some(0),
        (3, true) => Some(1),
        (2, true) => Some(2),
        (4, true) => Some(3),
        (2, false) => Some(1),
        _ => None,
    }
}

/// Slots per frame on SDOUT1.
pub const fn slots(tdm: bool) -> u8 {
    if tdm {
        4
    } else {
        2
    }
}

/// The ADC on its I2C bus.
pub struct Es7210<I2C> {
    i2c: I2C,
    addr: u8,
    cfg: Config,
}

impl<I2C: I2c> Es7210<I2C> {
    /// Take the bus. Nothing is sent.
    pub fn new(i2c: I2C, addr: u8, cfg: Config) -> Self {
        Self { i2c, addr, cfg }
    }

    /// Give the bus back.
    pub fn release(self) -> I2C {
        self.i2c
    }

    /// The configuration in use.
    pub fn config(&self) -> &Config {
        &self.cfg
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

    /// Replace the bits of `mask` in a register with those of `value`.
    pub async fn modify(&mut self, reg: u8, mask: u8, value: u8) -> Result<(), Error<I2C::Error>> {
        let v = self.read(reg).await?;
        self.write(reg, (v & !mask) | (value & mask)).await
    }

    async fn write_all(&mut self, writes: &[(u8, u8)]) -> Result<(), Error<I2C::Error>> {
        for &(r, v) in writes {
            self.write(r, v).await?;
        }
        Ok(())
    }

    /// Whether the ADC answers: reads the reset register (no driver checks an ID register; the
    /// chip's are undocumented).
    pub async fn probe(&mut self) -> Result<u8, Error<I2C::Error>> {
        self.read(reg::RESET).await
    }

    /// Reset and bring the ADC up as configured: slave, 16-bit I2S (or TDM), the selected
    /// inputs converting at their gains. MCLK should be running (start the I2S first); the
    /// steps are the vendor's `es7210_open`, `es7210_set_fs` and `es7210_enable`.
    pub async fn init(&mut self) -> Result<(), Error<I2C::Error>> {
        let cfg = self.cfg;
        let (mainclk, osr) = clock_regs(cfg.mclk_ratio).ok_or(Error::Config)?;
        if cfg.inputs & 0x0F == 0 {
            return Err(Error::Config);
        }
        // --- open (es7210.c: es7210_open) ---
        self.write_all(&[
            (reg::RESET, 0xFF),
            (reg::RESET, 0x41),
            (reg::CLOCK_OFF, 0x3F),
            (reg::TIME_CONTROL0, 0x30),
            (reg::TIME_CONTROL1, 0x30),
            (reg::ADC12_HPF2, 0x2A),
            (reg::ADC12_HPF1, 0x0A),
            (reg::ADC34_HPF2, 0x0A),
            (reg::ADC34_HPF1, 0x2A),
        ])
        .await?;
        // slave
        self.modify(reg::MODE_CONFIG, 0x01, 0x00).await?;
        let gain = |n: usize| {
            if cfg.inputs & (1 << n) != 0 {
                0x10 | gain_code(cfg.gain_db[n])
            } else {
                0x00
            }
        };
        let (pair12, pair34) = (
            cfg.inputs & (MIC1 | MIC2) != 0,
            cfg.inputs & (MIC3 | MIC4) != 0,
        );
        let mut clock_off = 0x3F;
        if pair12 {
            clock_off &= !0x0B;
        }
        if pair34 {
            clock_off &= !0x15;
        }
        self.write_all(&[
            // analog on, VMID 5 kΩ start; microphone bias 2.87 V
            (reg::ANALOG, 0x43),
            (reg::MIC12_BIAS, 0x70),
            (reg::MIC34_BIAS, 0x70),
            (reg::OSR, osr),
            (reg::MAINCLK, mainclk),
            // --- set_fs: 16-bit words, I2S ---
            (reg::SDP_INTERFACE1, 0x60),
            (reg::SDP_INTERFACE2, if cfg.tdm { 0x02 } else { 0x00 }),
            // --- the inputs (es7210_mic_select) and enable (es7210_start) ---
            (reg::MIC1_GAIN, gain(0)),
            (reg::MIC1_GAIN + 1, gain(1)),
            (reg::MIC1_GAIN + 2, gain(2)),
            (reg::MIC1_GAIN + 3, gain(3)),
            (reg::MIC1_POWER, 0x08),
            (reg::MIC1_POWER + 1, 0x08),
            (reg::MIC1_POWER + 2, 0x08),
            (reg::MIC1_POWER + 3, 0x08),
            (reg::POWER_DOWN, 0x00),
            (reg::MIC12_POWER, if pair12 { 0x00 } else { 0xFF }),
            (reg::MIC34_POWER, if pair34 { 0x00 } else { 0xFF }),
            (reg::CLOCK_OFF, clock_off),
            (reg::RESET, 0x71),
            (reg::RESET, 0x41),
        ])
        .await
    }

    /// PGA gain of input `mic` (1..=4) in dB (see [`gain_code`]); an input that is off stays
    /// off.
    pub async fn set_gain_db(&mut self, mic: u8, db: u8) -> Result<(), Error<I2C::Error>> {
        if !(1..=4).contains(&mic) {
            return Err(Error::Config);
        }
        self.cfg.gain_db[usize::from(mic - 1)] = db;
        self.modify(reg::MIC1_GAIN + mic - 1, 0x0F, gain_code(db))
            .await
    }

    /// Mute or unmute all four ADCs: the frames keep coming, filled with zeros.
    pub async fn set_mute(&mut self, mute: bool) -> Result<(), Error<I2C::Error>> {
        let v = if mute { 0x03 } else { 0x00 };
        self.modify(reg::ADC34_MUTE, 0x03, v).await?;
        self.modify(reg::ADC12_MUTE, 0x03, v).await
    }

    /// Power the inputs, the analog part and the clocks down (`es7210_stop`). Run
    /// [`Self::init`] to use the ADC again.
    pub async fn power_down(&mut self) -> Result<(), Error<I2C::Error>> {
        self.write_all(&[
            (reg::MIC1_POWER, 0xFF),
            (reg::MIC1_POWER + 1, 0xFF),
            (reg::MIC1_POWER + 2, 0xFF),
            (reg::MIC1_POWER + 3, 0xFF),
            (reg::MIC12_POWER, 0xFF),
            (reg::MIC34_POWER, 0xFF),
            (reg::ANALOG, 0xC0),
            (reg::CLOCK_OFF, 0x7F),
            (reg::POWER_DOWN, 0x07),
        ])
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gains() {
        let want = [
            (0, 0),
            (2, 0),
            (3, 1),
            (30, 10),
            (32, 10),
            (33, 11),
            (34, 12),
            (35, 12),
            (36, 13),
            (37, 14),
            (99, 14),
        ];
        for (db, code) in want {
            assert_eq!(gain_code(db), code, "{db} dB");
        }
    }

    #[test]
    fn slot_map() {
        let tdm: [Option<u8>; 4] = core::array::from_fn(|i| slot(i as u8 + 1, true));
        assert_eq!(tdm, [Some(0), Some(2), Some(1), Some(3)]);
        let i2s: [Option<u8>; 4] = core::array::from_fn(|i| slot(i as u8 + 1, false));
        assert_eq!(i2s, [Some(0), Some(1), None, None]);
        assert_eq!(slot(0, true), None);
        assert_eq!(slot(5, true), None);
        assert_eq!((slots(true), slots(false)), (4, 2));
    }

    #[test]
    fn clocks() {
        assert_eq!(clock_regs(256), Some((0xC1, 0x20)));
        assert_eq!(clock_regs(512), Some((0x81, 0x20)));
        assert_eq!(clock_regs(384), None);
        assert_eq!(clock_regs(0), None);
        assert_eq!(clock_regs(32 * 512), None);
    }
}
