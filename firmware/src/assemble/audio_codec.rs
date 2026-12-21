//! Audio on the S3: the I2S engine, both directions at once, at one fixed rate, for every way a
//! board wires its sound:
//!
//! * a codec (`board_codec`: ES8311, ES8388, ES8389) takes both directions on one I2S; an
//!   ES8156 is a DAC only, always beside an ADC;
//! * with an ES7210 or an ES7243E (`board_adc`) the codec is the speaker's DAC and the ADC takes
//!   the microphones (the ES7243E a stereo pair, the microphone left, no reference wired);
//! * without a codec an I2S amplifier or DAC plays (MAX98357A, NS4168, PCM510x: no control
//!   bus, only its enable), and the microphone is an ADC, an I2S MEMS microphone or a PDM
//!   microphone (`board_mic`: `i2s`, `pdm`; no reference: calls take turns);
//! * the microphone on an I2S port of its own (`board_mic_port = "own"`, its own clocks; a PDM
//!   microphone on I2S0, the only port with the PDM filter), else on the transmitter's; an I2S
//!   MEMS microphone there (`board_mic_port = "speaker"`) makes the port's slots 32 bits wide,
//!   the amplifier's word in both;
//! * an amplifier set up over I2C (`board_amp`): an AW88298 plays the I2S itself (the CoreS3:
//!   no codec, an ES7210 hears its output), an AW87559 after the codec; the engine sets it up
//!   with the codec, mutes it while nothing plays and powers it down with the codec;
//! * the codecs' MCLK from a clock generator (`board_mclk`: an Si5351 on the Echo Pyramid),
//!   set to 256 fs before they are;
//! * a voice DSP in front of the microphones (`board_codec = "dsp"`, `board_dsp`: an XMOS XU316
//!   or XVF3800 with its firmware in its own flash): 32-bit stereo slots at the DSP's rate
//!   (`[station.codec] rate`, the microphone's own link at `mic_rate`), the processed
//!   microphone in the left slot, the speaker's sample in both; the DSP cancels the echo, so
//!   no reference. An XU316 drives the clocks (`board_i2s_slave`). It is reset and its DAC set
//!   up once, when the engine starts (`dsp_boot`).
//!
//! Where the microphone and the speaker share one LRCK the board runs the I2S at
//! [`I2S_RATE`] (24 kHz) whenever any direction is open and resamples at the stream's edge:
//! the microphone 24 → 16 kHz, the speaker 16 → 24 kHz
//! when something plays at 16 kHz (24 kHz plays as it is). The backend sees the Core2's rates.
//!
//! **The engine** ([`engine_task`], on the APP core) owns the hardware. While a stream is
//! open it keeps both DMA rings going: the transmitter is the clock master and the receiver
//! runs on its clocks (signal loopback; a microphone's own port runs at the same rate on its
//! own), so the transmit ring must never run dry, also while only the microphone is open. Every [`TICK_MS`] it moves what the speaker stream queued into
//! the transmit ring (silence when nothing is queued, so that [`SILENCE_LEAD`] stays ahead of
//! the DMA), and what the receiver got into the microphone queue: one slot of the captured
//! frame is the microphone, another the echo reference (`desc::ECHO_SLOTS`, callaudio's
//! `EchoRef`), sample-aligned in the same frame, both decimated by the same filter. The
//! ES8311 alone returns its DAC signal in the right slot (`dac_reference_on_right`: bit for
//! bit what was played); with an ES7210 the frame is four TDM slots of 16 bits, the speaker's
//! signal wired to one input (board loopback), of which the receiver keeps the microphone's
//! and the reference's slot (the ring holds two samples a frame either way), and the
//! transmitter sends four slots too (64 BCLK per frame, WS at 50 %: the ES8311 reads slot 0 as
//! its left word), the sample in every slot. A read of the receive ring can end inside a frame; the rest of the frame is
//! kept for the next read (masking the count to whole frames swapped the channels every
//! 4 KiB in the bring-up). The codec is set up when the first stream opens and powered down
//! [`LINGER_MS`] after the last one closed.
//!
//! **Levels** (measured with speech on the board). The speaker's
//! volume is digital: `audiokit::volume` (+12 dB at 100 %, unity at 63 %, the look-ahead
//! limiter keeps the peaks below full scale) in front of a codec DAC fixed at −16 dB
//! ([`DAC_ATT_HALF_DB`]). Louder, the small speaker distorts on speech (at DAC −10 dB only
//! 8–11 dB of the echo is a linear function of what was played, at −16 dB 15–16 dB, the rest
//! being the room's noise), and no linear canceller removes distortion. The microphone gains
//! ([`MIC_PGA_DB`] 30 dB, [`MIC_ADC_DB`] 18 dB) leave the echo of the loudest volume at
//! −13 dBFS peak: no clipping, room for a voice on top. The sound modem's receiver opens the
//! microphone for a loud source (`AudioIn::open_loud`: a phone held to the board) with the
//! digital gain at [`MIC_ADC_LOUD_DB`] (0 dB) instead. An I2S MEMS or a PDM microphone has no
//! analog gain: its samples are scaled up in 6 dB steps as they arrive.
use core::{
    cell::RefCell,
    sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering::Relaxed},
};

use audiokit::{
    resample::Resampler,
    volume::{self, DELAY, VolumeLimiter},
};
use embassy_sync::{
    blocking_mutex::{Mutex, raw::CriticalSectionRawMutex as Cs},
    signal::Signal,
};
#[cfg(any(board_codec = "es8311", board_codec = "es8389"))]
use embassy_time::Delay;
use embassy_time::{Duration, Instant, Timer, with_timeout};
#[cfg(board_codec = "es8311")]
use es8311::{self, Es8311, SampleRate};
#[cfg(board_mic = "pdm")]
use esp_hal::i2s::master::{PdmConfig, PdmRxConfig, PdmSlotMode};
use esp_hal::{
    Async,
    dma::{DmaRxStreamBuf, DmaTxStreamBuf},
    gpio::AnyPin,
    i2s::master::{
        Channels, DataFormat, I2s, I2sRx, I2sRxDmaTransfer, I2sTx, I2sTxDmaTransfer, TdmConfig,
        TdmUnitConfig,
    },
    time::Rate,
};
use station::platform::{
    AudioDir, AudioError, AudioIn, AudioOut, DuplexLease, DuplexLock, MicStream, SpeakerStream,
};

use super::{I2cDev, desc, lines::Switch};

/// The I2S and codec rate, fixed.
pub const I2S_RATE: u32 = desc::CODEC_RATE;
/// What the microphone delivers (the echo canceller's rate).
pub const MIC_RATE: u32 = super::CAPS.audio.mic_rates[0];
/// The captured frame: its slots, the microphone's and the reference's (callaudio's `EchoRef`).
#[cfg_attr(not(board_adc = "es7210"), allow(dead_code))]
const SLOTS: usize = desc::ECHO_SLOTS.0 as usize;
/// The receiver keeps only these two slots, in slot order: two samples a frame in the ring.
#[cfg_attr(
    any(board_mic = "i2s", board_mic = "pdm", board_codec = "dsp"),
    allow(dead_code)
)]
const MIC_SLOT: usize = (desc::ECHO_SLOTS.1 > desc::ECHO_SLOTS.2) as usize;
#[cfg_attr(
    any(board_mic = "i2s", board_mic = "pdm", board_codec = "dsp"),
    allow(dead_code)
)]
const REF_SLOT: usize = 1 - MIC_SLOT;
/// Bytes of a frame in the receive ring: two 16-bit slots (the microphone's and the
/// reference's), an I2S MEMS microphone's 32-bit word, a PDM microphone's 16-bit sample, a
/// DSP's two 32-bit slots.
#[cfg(not(any(board_mic = "pdm", board_codec = "dsp")))]
const FRAME: usize = 4;
#[cfg(board_mic = "pdm")]
const FRAME: usize = 2;
#[cfg(board_codec = "dsp")]
const FRAME: usize = 8;
/// Bytes of a sample in the transmit ring: 16 bits, a 32-bit word (a port shared with an I2S
/// microphone: the word in both slots), or a DSP's two 32-bit slots.
const TX_BPS: usize = if cfg!(board_codec = "dsp") {
    8
} else if cfg!(board_mic_port = "speaker") {
    4
} else {
    2
};
/// The rate of the microphone's port (a DSP's own microphone link may differ).
const MIC_PORT_RATE: u32 = desc::MIC_PORT_RATE;
/// Codec DAC attenuation, half decibels: 32, the DAC at −16 dB. The volume setting acts in
/// front of it. Read when the codec is set up (the bring-up console can change it).
pub static DAC_ATT_HALF_DB: AtomicU8 = AtomicU8::new(desc::DAC_ATT_HALF_DB);
/// Microphone gains, dB: the ES8311's analog PGA (0..=30, 3 dB steps) and the gain the
/// firmware switches (the ES8311's digital gain, 0..=42 in 6 dB steps; the ES8388's and the
/// ES8389's PGA; an I2S or PDM microphone's scaling, 6 dB steps). Read when the codec is set up
/// (the bring-up console can change them for the next start).
#[cfg(all(
    board_codec = "es8311",
    not(any(board_adc = "es7210", board_adc = "es7243e"))
))]
pub static MIC_PGA_DB: AtomicU8 = AtomicU8::new(desc::MIC_PGA_DB);
#[cfg(not(any(board_adc = "es7210", board_adc = "es7243e")))]
pub static MIC_ADC_DB: AtomicU8 = AtomicU8::new(desc::MIC_ADC_DB);
/// The ADC's microphone gain, dB.
#[cfg(any(board_adc = "es7210", board_adc = "es7243e"))]
pub static MIC_ADC_DB: AtomicU8 = AtomicU8::new(desc::ADC_MIC_DB);
/// The digital gain for a loud source (`AudioIn::open_loud`: the sound modem, a phone at full
/// volume held to the board), dB: 18 dB more headroom than [`MIC_ADC_DB`]. At 18 dB the
/// modem's tones clip from a source as loud as this board's own speaker at its loudest
/// (−7 dBFS RMS), and 12 dB louder they no longer decode (`crates/sonic/README.md`);
/// at 0 dB the room's noise (−73 dBFS) is still far above the 16-bit floor, so a distant
/// phone decodes as before. Applied while such a stream is open, also to a codec that is
/// already up.
#[cfg(not(any(board_adc = "es7210", board_adc = "es7243e")))]
pub static MIC_ADC_LOUD_DB: AtomicU8 = AtomicU8::new(desc::MIC_ADC_LOUD_DB);
#[cfg(any(board_adc = "es7210", board_adc = "es7243e"))]
pub static MIC_ADC_LOUD_DB: AtomicU8 = AtomicU8::new(desc::ADC_MIC_LOUD_DB);
/// The open microphone stream is for a loud source.
static MIC_LOUD: AtomicBool = AtomicBool::new(false);

/// The microphone gain the open stream wants (the codec's digital gain, or the ADC's).
fn adc_gain_db() -> u8 {
    if MIC_LOUD.load(Relaxed) {
        MIC_ADC_LOUD_DB.load(Relaxed)
    } else {
        MIC_ADC_DB.load(Relaxed)
    }
}

/// Transmit ring: descriptors of 10.7 ms (256 mono samples), 170 ms in all (a DSP's: 256
/// stereo 32-bit samples, 5.3 ms at 48 kHz, its leads 64 ms).
const TX_DESC: usize = 256 * TX_BPS;
const TX_RING: usize = 16 * TX_DESC;
/// Receive ring: descriptors of 10.7 ms (256 frames), 170 ms in all (a DSP's: 8 of them).
const RX_DESC: usize = 256 * FRAME;
const RX_RING: usize = if cfg!(board_codec = "dsp") { 8 } else { 16 } * RX_DESC;
/// The engine's period.
const TICK_MS: u64 = 4;
/// Bytes kept queued in the transmit ring when the speaker has nothing (128 ms, as long as the
/// microphone's queue): longer than anything else on the APP core keeps the engine waiting.
/// The transmitter is the clock master: when its ring runs dry both directions stop and the
/// microphone loses time, which no receiver of the sound modem survives. The sound receiver's
/// preamble search holds the core for up to 47 ms, with a redraw of its page 58 ms
/// (`crates/sonic/README.md`; 64 ms of lead were too close).
const SILENCE_LEAD: usize = 12 * TX_DESC;
/// The most the speaker's samples fill the transmit ring (128 ms).
const MAX_LEAD: usize = 12 * TX_DESC;
/// The speaker's queue in front of the ring, samples at 24 kHz (85 ms).
const SPK_Q: usize = 2048;
/// The microphone's queue, samples at 16 kHz (128 ms).
const MIC_Q: usize = 2048;
/// Microphone frames (24 kHz) muted after the codec's start: its ADC starts with a click of a
/// few full-scale samples about 25 ms in (seen on every start), then settles for about 80 ms
/// more (from −26 dBFS RMS, 3 dB per 10 ms, to the room's −55 dBFS at about 140 ms; measured
/// on W1 in 17 starts: the session's barge-in detector took it for speech at 130 ms).
const MIC_SETTLE: usize = (I2S_RATE / 1000 * desc::MIC_SETTLE_MS) as usize;
/// The codec stays up this long after the last stream closed (the turns of a call, a tone
/// before a recording).
const LINGER_MS: u64 = 500;

// ---------------------------------------------------------------------------------------------
// what the engine and the streams share (all on the APP core; short critical sections)

struct Ring<const N: usize> {
    buf: [i16; N],
    head: usize,
    len: usize,
}

impl<const N: usize> Ring<N> {
    const fn new() -> Self {
        Self {
            buf: [0; N],
            head: 0,
            len: 0,
        }
    }
    fn room(&self) -> usize {
        N - self.len
    }
    /// Appends what fits; returns how many.
    fn push(&mut self, s: &[i16]) -> usize {
        let n = s.len().min(self.room());
        for (k, &v) in s[..n].iter().enumerate() {
            self.buf[(self.head + self.len + k) % N] = v;
        }
        self.len += n;
        n
    }
    /// Takes up to `out.len()`; returns how many.
    fn pop(&mut self, out: &mut [i16]) -> usize {
        let n = out.len().min(self.len);
        for (k, o) in out[..n].iter_mut().enumerate() {
            *o = self.buf[(self.head + k) % N];
        }
        self.head = (self.head + n) % N;
        self.len -= n;
        n
    }
    fn clear(&mut self) {
        self.len = 0;
    }
}

struct Queues {
    spk: Ring<SPK_Q>,
    mic: Ring<MIC_Q>,
    /// The reference, sample for sample with `mic`.
    reference: Ring<MIC_Q>,
    /// Microphone samples dropped at a full queue (nobody read them in time).
    mic_lost: u32,
}

static Q: Mutex<Cs, RefCell<Queues>> = Mutex::new(RefCell::new(Queues {
    spk: Ring::new(),
    mic: Ring::new(),
    reference: Ring::new(),
    mic_lost: 0,
}));

static MIC_ON: AtomicBool = AtomicBool::new(false);
static SPK_ON: AtomicBool = AtomicBool::new(false);
/// A microphone stream opened: the engine starts its decimators afresh.
static MIC_FRESH: AtomicBool = AtomicBool::new(false);
const STOPPED: u8 = 0;
const STARTING: u8 = 1;
const RUNNING: u8 = 2;
const FAILED: u8 = 3;
static STATE: AtomicU8 = AtomicU8::new(STOPPED);
/// Something was opened: the engine wakes up.
static WANT: Signal<Cs, ()> = Signal::new();
/// New microphone samples / room in the speaker's queue.
static MIC_DATA: Signal<Cs, ()> = Signal::new();
static SPK_ROOM: Signal<Cs, ()> = Signal::new();
/// Samples (24 kHz) in the transmit ring ahead of the DMA, after the engine's last run.
static TX_LEAD: AtomicU32 = AtomicU32::new(0);
/// Restarts of the DMA (a ring ran dry or full: the APP core was away longer than it holds).
pub static RESTARTS: AtomicU32 = AtomicU32::new(0);
/// The longest time between two runs of the engine since the microphone opened, microseconds
/// (the receive ring holds 170 ms, the microphone's queue 128 ms).
pub static PUMP_GAP_MAX_US: AtomicU32 = AtomicU32::new(0);

// ---------------------------------------------------------------------------------------------
// the engine

/// The peripherals of the audio path: the speaker's port, and the receiver's data on it or the
/// microphone's own port.
pub struct Parts {
    pub i2s: desc::AudioPeriph,
    pub dma: desc::AudioDma,
    /// (for the parts that need it: codecs, ADCs)
    pub mclk: Option<AnyPin<'static>>,
    pub bclk: AnyPin<'static>,
    pub ws: AnyPin<'static>,
    pub dout: AnyPin<'static>,
    #[cfg(not(board_mic_port = "own"))]
    pub din: AnyPin<'static>,
    #[cfg(board_mic_port = "own")]
    pub mic: MicPort,
    /// The codec's and the amplifier's supply, the amplifier's enable.
    pub supply: desc::AudioSupplyLine,
    pub amp: desc::AmpLine,
    /// A voice DSP's reset, and its SPI control port where it has one.
    #[cfg(board_codec = "dsp")]
    pub dsp_reset: desc::DspResetLine,
    #[cfg(board_dsp_bus = "spi")]
    pub dsp_spi: DspSpi,
}

/// The microphone's I2S port: its clocks (a PDM microphone's clock on `ws`) and data.
#[cfg(board_mic_port = "own")]
pub struct MicPort {
    pub i2s: desc::MicPeriph,
    pub dma: desc::MicDma,
    pub mclk: Option<AnyPin<'static>>,
    pub bclk: Option<AnyPin<'static>>,
    pub ws: AnyPin<'static>,
    pub din: AnyPin<'static>,
}

/// A voice DSP's SPI control port (the Satellite1's XU316): the bus, its chip select.
#[cfg(board_dsp_bus = "spi")]
pub struct DspSpi {
    pub spi: esp_hal::spi::master::Spi<'static, Async>,
    pub cs: esp_hal::gpio::Output<'static>,
}

#[cfg(board_dsp_bus = "spi")]
impl embedded_hal_async::spi::ErrorType for DspSpi {
    type Error = esp_hal::spi::Error;
}

#[cfg(board_dsp_bus = "spi")]
impl embedded_hal_async::spi::SpiDevice for DspSpi {
    async fn transaction(
        &mut self,
        ops: &mut [embedded_hal_async::spi::Operation<'_, u8>],
    ) -> Result<(), Self::Error> {
        use embedded_hal_async::spi::{Operation, SpiBus};
        self.cs.set_low();
        let mut r = Ok(());
        for op in ops {
            r = match op {
                Operation::Read(b) => SpiBus::read(&mut self.spi, b).await,
                Operation::Write(b) => SpiBus::write(&mut self.spi, b).await,
                Operation::Transfer(rd, wr) => SpiBus::transfer(&mut self.spi, rd, wr).await,
                Operation::TransferInPlace(b) => SpiBus::transfer_in_place(&mut self.spi, b).await,
                Operation::DelayNs(ns) => {
                    Timer::after(Duration::from_micros(u64::from(*ns).div_ceil(1000))).await;
                    Ok(())
                }
            };
            if r.is_err() {
                break;
            }
        }
        let _ = SpiBus::flush(&mut self.spi).await;
        self.cs.set_high();
        r
    }
}

/// The hardware, owned by [`engine_task`].
pub struct Engine {
    tx: Option<I2sTx<'static, Async>>,
    rx: Option<I2sRx<'static, Async>>,
    tbuf: Option<DmaTxStreamBuf>,
    rbuf: Option<DmaRxStreamBuf>,
    #[cfg_attr(
        not(any(
            board_codec = "es8311",
            board_codec = "es8388",
            board_codec = "es8389",
            board_codec = "es8156",
            board_adc = "es7210",
            board_adc = "es7243e",
            board_amp = "aw88298",
            board_amp = "aw87559",
            board_codec = "dsp"
        )),
        allow(dead_code)
    )]
    i2c: I2cDev,
    supply: desc::AudioSupplyLine,
    amp: desc::AmpLine,
    #[cfg(board_codec = "dsp")]
    dsp_reset: desc::DspResetLine,
    #[cfg(board_dsp_bus = "spi")]
    dsp_spi: DspSpi,
}

/// What the board runs on the APP core besides the station's tasks: the audio engine.
pub struct AppCore {
    engine: Engine,
}

/// Start the board's tasks on the APP core's executor (`main`, next to the station's).
pub fn spawn_app_core(spawner: embassy_executor::Spawner, parts: AppCore) {
    spawner.spawn(engine_task(parts.engine).unwrap());
}

/// Build the I2S (PRO core, at start-up); the engine runs on the APP core. One lock for both
/// directions.
pub(super) fn init(p: Parts, i2c: I2cDev, lock: &'static DuplexLock) -> (Mic, Speaker, AppCore) {
    // Philips, 16-bit samples in 16-bit slots, MCLK = 256 fs (what the codec is set up for),
    // WS at half the frame, the transmitter's one sample in every slot, the receiver's every
    // slot (stereo: microphone left, DAC reference right) on the transmitter's BCLK and WS
    #[cfg(not(any(board_codec = "dsp", board_mic_port = "speaker")))]
    let unit = TdmUnitConfig::new_tdm_philips()
        .with_sample_rate(Rate::from_hz(I2S_RATE))
        .with_data_format(DataFormat::Data16Channel16);
    // (a DSP's link, a port shared with an I2S microphone: 32-bit slots)
    #[cfg(any(board_codec = "dsp", board_mic_port = "speaker"))]
    let unit = TdmUnitConfig::new_tdm_philips()
        .with_sample_rate(Rate::from_hz(I2S_RATE))
        .with_data_format(DataFormat::Data32Channel32);
    #[cfg(not(any(board_adc = "es7210", board_codec = "dsp", board_mic_port = "speaker")))]
    let (tx_ch, rx_ch) = (Channels::MONO, Channels::STEREO);
    #[cfg(board_codec = "dsp")]
    let (tx_ch, rx_ch) = (Channels::STEREO, Channels::STEREO);
    // (the speaker's word in both slots, the microphone's in the slot its L/R strap picks)
    #[cfg(board_mic_port = "speaker")]
    let (tx_ch, rx_ch) = (
        Channels::MONO,
        Channels::new(2, 1 << desc::MIC_SLOT_RIGHT as u8, None),
    );
    #[cfg(board_adc = "es7210")]
    let (tx_ch, rx_ch) = (
        Channels::new(SLOTS as u8, 0b1, None),
        Channels::new(
            SLOTS as u8,
            1 << desc::ECHO_SLOTS.1 | 1 << desc::ECHO_SLOTS.2,
            None,
        ),
    );
    let cfg = TdmConfig::new_tdm_philips().with_tx_config(unit.with_channels(tx_ch));
    #[cfg(not(board_mic_port = "own"))]
    let cfg = cfg
        .with_rx_config(unit.with_channels(rx_ch))
        .with_signal_loopback(true);
    let mut i2s = I2s::new(p.i2s, p.dma, cfg).unwrap();
    // (a DSP that drives the clocks drives MCLK too)
    if let Some(mclk) = p.mclk.filter(|_| !cfg!(board_i2s_slave = "dsp")) {
        i2s = i2s.with_mclk(mclk);
    }
    let i2s = i2s.into_async();
    #[cfg(not(board_i2s_slave = "dsp"))]
    let tx = i2s
        .i2s_tx
        .with_bclk(p.bclk)
        .with_ws(p.ws)
        .with_dout(p.dout)
        .build();
    // (the DSP drives BCLK and WS: they are inputs, the transmitter a slave)
    #[cfg(board_i2s_slave = "dsp")]
    let tx = {
        let tx = i2s.i2s_tx.with_dout(p.dout).build();
        slave(desc::AUDIO_I2S_PORT, true, p.bclk, p.ws);
        tx
    };
    #[cfg(not(board_mic_port = "own"))]
    let rx = i2s.i2s_rx.with_din(p.din).build();
    #[cfg(board_mic_port = "own")]
    let rx = mic_rx(p.mic, unit.with_channels(rx_ch));
    let engine = Engine {
        tx: Some(tx),
        rx: Some(rx),
        tbuf: Some(esp_hal::dma_tx_stream_buffer!(TX_RING, TX_DESC)),
        rbuf: Some(esp_hal::dma_rx_stream_buffer!(RX_RING, RX_DESC)),
        i2c,
        supply: p.supply,
        amp: p.amp,
        #[cfg(board_codec = "dsp")]
        dsp_reset: p.dsp_reset,
        #[cfg(board_dsp_bus = "spi")]
        dsp_spi: p.dsp_spi,
    };
    (Mic::new(lock), Speaker::new(lock), AppCore { engine })
}

/// The receiver on the microphone's own port, at the speaker's rate: an I2S MEMS microphone's
/// 32-bit word in its slot (the L/R strap's), a PDM microphone through the PDM filter, an ADC
/// as on a shared port (`unit`).
#[cfg(board_mic_port = "own")]
fn mic_rx(m: MicPort, #[allow(unused)] unit: TdmUnitConfig) -> I2sRx<'static, Async> {
    #[cfg(board_mic = "i2s")]
    let unit = TdmUnitConfig::new_tdm_philips()
        .with_sample_rate(Rate::from_hz(I2S_RATE))
        .with_data_format(DataFormat::Data32Channel32)
        .with_channels(Channels::new(2, 1 << desc::MIC_SLOT_RIGHT as u8, None));
    #[cfg(board_codec = "dsp")]
    let unit = TdmUnitConfig::new_tdm_philips()
        .with_sample_rate(Rate::from_hz(MIC_PORT_RATE))
        .with_data_format(DataFormat::Data32Channel32)
        .with_channels(Channels::STEREO);
    #[cfg(board_mic = "pdm")]
    let i2s = I2s::new_pdm(
        m.i2s,
        m.dma,
        PdmConfig::rx_only(PdmRxConfig::new_pcm_default(
            Rate::from_hz(I2S_RATE),
            PdmSlotMode::Mono,
        )),
    );
    #[cfg(not(board_mic = "pdm"))]
    let i2s = I2s::new(
        m.i2s,
        m.dma,
        TdmConfig::new_tdm_philips().with_rx_config(unit),
    );
    let mut i2s = i2s.unwrap();
    if let Some(mclk) = m.mclk {
        i2s = i2s.with_mclk(mclk);
    }
    #[allow(unused_mut)]
    let mut rx = i2s.into_async().i2s_rx;
    // (a DSP drives its microphone link's clocks)
    #[cfg(board_i2s_slave = "dsp")]
    {
        let rx = rx.with_din(m.din).build();
        slave(desc::MIC_I2S_PORT, false, m.bclk.unwrap(), m.ws);
        return rx;
    }
    #[allow(unreachable_code)]
    {
        if let Some(bclk) = m.bclk {
            rx = rx.with_bclk(bclk);
        }
        // (a PDM microphone's clock is the word select's signal)
        rx.with_ws(m.ws).with_din(m.din).build()
    }
}

/// Make I2S `port`'s transmitter (`tx`) or receiver a slave of the BCLK and WS on these pins:
/// esp-hal's driver is a master only, so its mode bits and the pins' input signals are set
/// here, after it.
#[cfg(board_i2s_slave = "dsp")]
fn slave(port: u8, tx: bool, bclk: AnyPin<'static>, ws: AnyPin<'static>) {
    use esp_hal::gpio::InputSignal;
    let (bck_in, ws_in) = match (port, tx) {
        (0, true) => (InputSignal::I2S0O_BCK, InputSignal::I2S0O_WS),
        (0, false) => (InputSignal::I2S0I_BCK, InputSignal::I2S0I_WS),
        (_, true) => (InputSignal::I2S1O_BCK, InputSignal::I2S1O_WS),
        (_, false) => (InputSignal::I2S1I_BCK, InputSignal::I2S1I_WS),
    };
    bck_in.connect_to(&bclk);
    ws_in.connect_to(&ws);
    macro_rules! to_slave {
        ($regs:expr) => {
            if tx {
                $regs.tx_conf().modify(|_, w| w.tx_slave_mod().set_bit());
                $regs.tx_conf().modify(|_, w| w.tx_update().set_bit());
            } else {
                $regs.rx_conf().modify(|_, w| w.rx_slave_mod().set_bit());
                $regs.rx_conf().modify(|_, w| w.rx_update().set_bit());
            }
        };
    }
    match port {
        0 => to_slave!(esp_hal::peripherals::I2S0::regs()),
        _ => to_slave!(esp_hal::peripherals::I2S1::regs()),
    }
}

type Tx = I2sTxDmaTransfer<'static, Async, DmaTxStreamBuf>;
type Rx = I2sRxDmaTransfer<'static, Async, DmaRxStreamBuf>;

/// The running DMA transfers and the receive side's state.
struct Run {
    tt: Tx,
    rt: Rx,
    /// The part of a frame a read ended in.
    chunk: [u8; RX_DESC + FRAME],
    carry: usize,
    dec_mic: Resampler,
    dec_ref: Resampler,
    /// Microphone frames still to mute ([`MIC_SETTLE`]).
    settle: usize,
}

impl Engine {
    /// Both transfers from the start, the transmitter with [`SILENCE_LEAD`] of silence.
    fn start_dma(&mut self) -> Option<(Tx, Rx)> {
        let (tx, rx) = (self.tx.take()?, self.rx.take()?);
        let (tbuf, rbuf) = (self.tbuf.take()?, self.rbuf.take()?);
        // a stream buffer that has been used remembers its fill level: rebuild it
        let (d, b) = tbuf.split();
        let mut tbuf = DmaTxStreamBuf::new(d, b).ok()?;
        tbuf.push_with(|b| {
            b[..SILENCE_LEAD].fill(0);
            SILENCE_LEAD
        });
        // the receiver first: it runs on the transmitter's clocks and starts with them
        let rt = match rx.read(rbuf) {
            Ok(t) => t,
            Err((e, rx, b)) => {
                log::warn!("audio: rx start: {e:?}");
                (self.rx, self.rbuf, self.tx, self.tbuf) =
                    (Some(rx), Some(b), Some(tx), Some(tbuf));
                return None;
            }
        };
        match tx.write(tbuf) {
            Ok(tt) => Some((tt, rt)),
            Err((e, tx, b)) => {
                log::warn!("audio: tx start: {e:?}");
                let (rx, rb) = rt.stop();
                (self.rx, self.rbuf, self.tx, self.tbuf) = (Some(rx), Some(rb), Some(tx), Some(b));
                None
            }
        }
    }

    fn stop_dma(&mut self, tt: Tx, rt: Rx) {
        let (tx, tb) = tt.stop();
        let (rx, rb) = rt.stop();
        (self.tx, self.tbuf, self.rx, self.rbuf) = (Some(tx), Some(tb), Some(rx), Some(rb));
    }

    #[cfg(board_codec = "es8311")]
    fn codec(&self) -> Es8311<I2cDev> {
        Es8311::new(
            self.i2c,
            desc::CODEC_ADDR,
            es8311::Config {
                #[cfg(not(any(board_adc = "es7210", board_adc = "es7243e")))]
                mic_pga_db: MIC_PGA_DB.load(Relaxed),
                #[cfg(not(any(board_adc = "es7210", board_adc = "es7243e")))]
                adc_gain_db: adc_gain_db(),
                // (its ADC unused: the ADC takes the microphones)
                #[cfg(any(board_adc = "es7210", board_adc = "es7243e"))]
                mic_pga_db: 0,
                #[cfg(any(board_adc = "es7210", board_adc = "es7243e"))]
                adc_gain_db: 0,
                dac_volume_half_db: -i16::from(DAC_ATT_HALF_DB.load(Relaxed)),
                dac_reference_on_right: cfg!(not(any(board_adc = "es7210", board_adc = "es7243e"))),
                reset_first: true,
                mclk_from_bclk: cfg!(board_codec_clock = "bclk"),
            },
        )
    }

    /// The ES8156: the speaker's DAC.
    #[cfg(board_codec = "es8156")]
    fn codec(&self) -> es8156::Es8156<I2cDev> {
        es8156::Es8156::new(
            self.i2c,
            desc::CODEC_ADDR,
            es8156::Config {
                volume_half_db: -i16::from(DAC_ATT_HALF_DB.load(Relaxed)),
            },
        )
    }

    /// The ES8388: the microphone on the left ADC at its gain, the right ADC the speaker's signal
    /// at 0 dB on a board-loopback board (else a second microphone), the board's output pair.
    #[cfg(board_codec = "es8388")]
    fn codec(&self) -> es8388::Es8388<I2cDev> {
        let db = adc_gain_db();
        es8388::Es8388::new(
            self.i2c,
            desc::CODEC_ADDR,
            es8388::Config {
                left_pga_db: db,
                right_pga_db: if super::CAPS.audio.echo_ref { 0 } else { db },
                output: desc::CODEC_OUTPUT,
                dac_volume_half_db: -i16::from(DAC_ATT_HALF_DB.load(Relaxed)),
                ..es8388::Config::DEFAULT
            },
        )
    }

    /// The ES8389: the microphone at its gain, the right DAC's signal in the right slot.
    #[cfg(board_codec = "es8389")]
    fn codec(&self) -> es8389::Es8389<I2cDev> {
        es8389::Es8389::new(
            self.i2c,
            desc::CODEC_ADDR,
            es8389::Config {
                mic_pga_db: adc_gain_db(),
                dac_volume_half_db: -i16::from(DAC_ATT_HALF_DB.load(Relaxed)),
                // (the board's reference: `echo_ref = "codec-internal"`)
                dac_reference_on_right: super::CAPS.audio.echo_ref
                    && cfg!(not(any(board_adc = "es7210", board_adc = "es7243e"))),
                ..es8389::Config::DEFAULT
            },
        )
    }

    /// The ES7210: the microphones' inputs at their gain, the reference's at its own, TDM.
    #[cfg(board_adc = "es7210")]
    fn adc(&self) -> es7210::Es7210<I2cDev> {
        let mut gain_db = [0; 4];
        for (k, g) in gain_db.iter_mut().enumerate() {
            if desc::ADC_REF_INPUTS & (1 << k) != 0 {
                *g = desc::ADC_REF_DB;
            } else {
                *g = adc_gain_db();
            }
        }
        es7210::Es7210::new(
            self.i2c,
            desc::MIC_ADDR,
            es7210::Config {
                inputs: desc::ADC_MIC_INPUTS | desc::ADC_REF_INPUTS,
                gain_db,
                tdm: SLOTS == 4,
                mclk_ratio: 256,
            },
        )
    }

    /// The ES7243E: the microphone on AIN1 at its gain, AIN2 at none.
    #[cfg(board_adc = "es7243e")]
    fn adc(&self) -> es7243e::Es7243e<I2cDev> {
        es7243e::Es7243e::new(
            self.i2c,
            desc::MIC_ADDR,
            es7243e::Config {
                pga1_db: adc_gain_db(),
                pga2_db: 0,
            },
        )
    }

    /// The AW88298: the speaker on the I2S, its attenuation the DAC's.
    #[cfg(board_amp = "aw88298")]
    fn amp_chip(&self) -> aw88298::Aw88298<I2cDev> {
        aw88298::Aw88298::new(self.i2c, desc::AMP_ADDR)
    }

    /// The AW87559 after the codec.
    #[cfg(board_amp = "aw87559")]
    fn amp_chip(&self) -> aw87559::Aw87559<I2cDev> {
        aw87559::Aw87559::new(self.i2c, desc::AMP_ADDR)
    }

    /// The TAS2780 behind the DSP (the Satellite1's speaker).
    #[cfg(board_amp = "tas2780")]
    fn amp_chip(&self) -> tas2780::Tas2780<I2cDev> {
        tas2780::Tas2780::new(self.i2c, desc::AMP_ADDR)
    }

    /// The amplifier on I2C on (unmuted) while the speaker plays, else off (muted).
    async fn amp_i2c(&self, on: bool) {
        #[cfg(board_amp = "tas2780")]
        let r = self.amp_chip().set_mute(!on).await.map_err(|_| ());
        #[cfg(board_amp = "aw88298")]
        let r = self.amp_chip().set_mute(!on).await.map_err(|_| ());
        #[cfg(board_amp = "aw87559")]
        let r = self.amp_chip().set_enabled(on).await.map_err(|_| ());
        #[cfg(not(any(board_amp = "aw88298", board_amp = "aw87559", board_amp = "tas2780")))]
        let r: Result<(), ()> = {
            let _ = on;
            Ok(())
        };
        if r.is_err() {
            log::warn!("audio: amplifier not switched");
        }
    }

    /// The microphone's gain while the codec is up (a stream for a loud source opened or
    /// closed).
    async fn set_mic_gain(&self, db: u8) {
        #[cfg(all(
            board_codec = "es8311",
            not(any(board_adc = "es7210", board_adc = "es7243e"))
        ))]
        let r = self.codec().set_adc_gain_db(db).await.map_err(|_| ());
        #[cfg(all(
            board_codec = "es8388",
            not(any(board_adc = "es7210", board_adc = "es7243e"))
        ))]
        let r = {
            let reference = if super::CAPS.audio.echo_ref { 0 } else { db };
            self.codec().set_pga_db(db, reference).await.map_err(|_| ())
        };
        #[cfg(all(
            board_codec = "es8389",
            not(any(board_adc = "es7210", board_adc = "es7243e"))
        ))]
        let r = self.codec().set_mic_pga_db(db).await.map_err(|_| ());
        // (an I2S or PDM microphone: its samples are scaled as they arrive, `pump`; a DSP's
        // has no gain here)
        #[cfg(any(board_mic = "i2s", board_mic = "pdm", board_codec = "dsp"))]
        let r: Result<(), ()> = {
            let _ = db;
            Ok(())
        };
        #[cfg(board_adc = "es7210")]
        let r = {
            let mut adc = self.adc();
            let mut r = Ok(());
            for k in 0..4u8 {
                if desc::ADC_MIC_INPUTS & (1 << k) != 0 {
                    r = r.and(adc.set_gain_db(k + 1, db).await.map_err(|_| ()));
                }
            }
            r
        };
        #[cfg(board_adc = "es7243e")]
        let r = self.adc().set_pga_db(db, 0).await.map_err(|_| ());
        if r.is_err() {
            log::warn!("audio: microphone gain not set");
        }
    }

    /// The codec (and the ADC), with MCLK running. (Without a codec or an ADC: nothing to set
    /// up; an I2S amplifier plays what its port carries.)
    async fn codec_up(&self) -> bool {
        // (a DSP and its DAC were set up once, at the engine's start: `dsp_boot`)
        // the codecs' MCLK first: 256 fs from the clock generator
        #[cfg(board_mclk = "si5351")]
        {
            let (addr, out, xtal) = desc::MCLK_CLOCK;
            let mut clock = si5351::Si5351::new(self.i2c, addr, xtal);
            let ok = clock.init(si5351::Load::Pf10).await.is_ok()
                && clock
                    .set_mclk(out, I2S_RATE, &mut embassy_time::Delay)
                    .await
                    .is_ok();
            if !ok {
                log::warn!("audio: the MCLK generator did not answer");
                return false;
            }
        }
        #[cfg(any(
            board_codec = "es8311",
            board_codec = "es8388",
            board_codec = "es8389",
            board_codec = "es8156"
        ))]
        #[allow(unused_mut)]
        let mut codec = self.codec();
        #[cfg(board_codec = "es8311")]
        if let Err(e) = codec.init(SampleRate::Hz24000, &mut Delay).await {
            log::warn!("audio: codec: {e:?}");
            return false;
        }
        #[cfg(any(board_codec = "es8388", board_codec = "es8389", board_codec = "es8156"))]
        if let Err(e) = codec.init().await {
            log::warn!("audio: codec: {e:?}");
            return false;
        }
        #[cfg(all(
            any(board_codec = "es8311", board_codec = "es8388", board_codec = "es8389"),
            any(board_adc = "es7210", board_adc = "es7243e")
        ))]
        {
            // the codec as the speaker's DAC only (the vendor's DAC mode)
            if let Err(e) = codec.set_mic_mute(true).await {
                log::warn!("audio: codec: {e:?}");
                return false;
            }
        }
        #[cfg(any(board_adc = "es7210", board_adc = "es7243e"))]
        if let Err(e) = self.adc().init().await {
            log::warn!("audio: ADC: {e:?}");
            return false;
        }
        // the amplifier, muted until the speaker plays: the AW88298 on the transmitter's frame
        // (four TDM slots beside an ES7210: 64 bit clocks), at the DAC's attenuation
        #[cfg(board_amp = "aw88298")]
        {
            let bck = if SLOTS == 4 {
                aw88298::Bck::Fs64
            } else {
                aw88298::Bck::Fs32
            };
            let mut amp = self.amp_chip();
            let ok = amp.init_with(I2S_RATE, bck).await.is_ok()
                && amp
                    .set_volume_half_db(DAC_ATT_HALF_DB.load(Relaxed))
                    .await
                    .is_ok()
                && amp.set_mute(true).await.is_ok();
            if !ok {
                log::warn!("audio: the amplifier did not answer");
                return false;
            }
        }
        #[cfg(board_amp = "aw87559")]
        if self
            .amp_chip()
            .set_gain_half_db(desc::AMP_GAIN_HALF_DB)
            .await
            .is_err()
        {
            log::warn!("audio: the amplifier did not answer");
            return false;
        }
        true
    }

    /// The DSP from its reset to running its firmware, then what it feeds: the DAC (its MCLK
    /// and BCLK come from the DSP) and an amplifier on I2C. Once, at the engine's start; the
    /// DSP's firmware stays as its own flash has it (no updates from here).
    #[cfg(board_codec = "dsp")]
    async fn dsp_boot(&mut self) {
        #[cfg(not(board_dsp_bus = "spi"))]
        let timing = xmos::FFVA_RESET;
        #[cfg(board_dsp_bus = "spi")]
        let timing = xmos::SAT1_RESET;
        self.dsp_reset.set(true).await;
        Timer::after(Duration::from_millis(timing.pulse_ms as u64)).await;
        self.dsp_reset.set(false).await;
        Timer::after(Duration::from_millis(timing.boot_ms as u64)).await;
        #[cfg(all(board_dsp = "xu316", not(board_dsp_bus = "spi")))]
        {
            let mut dsp = xmos::XmosI2c::new(self.i2c, desc::CODEC_ADDR);
            match dsp.version().await {
                Ok(v) => log::info!("audio: XU316 firmware {}.{}.{}", v[0], v[1], v[2]),
                Err(_) => log::warn!("audio: the XU316 did not answer"),
            }
            if dsp.set_speaker_mute(false).await.is_err() {
                log::warn!("audio: the XU316's playback not unmuted");
            }
        }
        #[cfg(board_dsp = "xvf3800")]
        {
            let mut v = [0u8; 3];
            match xmos::XmosI2c::new(self.i2c, desc::CODEC_ADDR)
                .read(xmos::xvf::VERSION, &mut v)
                .await
            {
                Ok(()) => log::info!("audio: XVF3800 firmware {}.{}.{}", v[0], v[1], v[2]),
                Err(_) => log::warn!("audio: the XVF3800 did not answer"),
            }
        }
        #[cfg(board_dsp_bus = "spi")]
        match xmos::XmosSpi::new(&mut self.dsp_spi).version().await {
            Ok(v) => log::info!(
                "audio: XU316 firmware {}.{}.{}.{}.{}",
                v[0],
                v[1],
                v[2],
                v[3],
                v[4]
            ),
            Err(_) => log::warn!("audio: the XU316 did not answer on SPI"),
        }
        #[allow(unused_variables)]
        let att = -(DAC_ATT_HALF_DB.load(Relaxed) as i16) as i8;
        #[cfg(board_dac = "tlv320aic3204")]
        {
            let mut dac = tlv320aic3x::Aic3204::new(self.i2c);
            let ok = dac.init().await.is_ok();
            Timer::after(Duration::from_millis(tlv320aic3x::AIC3204_SETTLE_MS as u64)).await;
            if !ok || dac.power_dacs(att).await.is_err() {
                log::warn!("audio: the AIC3204 did not answer");
            }
        }
        #[cfg(board_dac = "tlv320aic3104")]
        let _ = att;
        #[cfg(board_dac = "pcm5122")]
        {
            let mut dac = pcm5122::Pcm5122::new(self.i2c, desc::DAC_ADDR);
            let dvol = pcm5122::DVOL_0DB.saturating_add(DAC_ATT_HALF_DB.load(Relaxed));
            let ok = dac
                .init(pcm5122::Bits::B32, dvol, &mut embassy_time::Delay)
                .await
                .is_ok()
                && dac.set_mute(false).await.is_ok();
            if !ok {
                log::warn!("audio: the PCM5122 did not answer");
            }
        }
        #[cfg(board_amp = "tas2780")]
        {
            let mut amp = self.amp_chip();
            let ok = amp
                .init(tas2780::ESPHOME, &mut embassy_time::Delay)
                .await
                .is_ok()
                && amp.activate().await.is_ok()
                && amp.set_mute(true).await.is_ok();
            if !ok {
                log::warn!("audio: the TAS2780 did not answer");
            }
        }
        DSP_BOOTING.store(false, Relaxed);
        log::info!("audio: DSP up; links at {I2S_RATE} Hz, the microphone's at {MIC_PORT_RATE} Hz");
    }

    /// Supply, clocks, codec.
    async fn start(&mut self) -> Option<Run> {
        self.supply.set(true).await;
        Timer::after(Duration::from_millis(20)).await;
        let Some((tt, rt)) = self.start_dma() else {
            self.supply.set(false).await;
            return None;
        };
        // (the codec needs MCLK while it is set up: it runs now)
        if !self.codec_up().await {
            self.stop_dma(tt, rt);
            self.supply.set(false).await;
            return None;
        }
        #[cfg(board_adc = "es7243e")]
        log::info!(
            "audio: codec and ADC up at {I2S_RATE} Hz (microphone {} dB, DAC -{}.{} dB)",
            adc_gain_db(),
            DAC_ATT_HALF_DB.load(Relaxed) / 2,
            DAC_ATT_HALF_DB.load(Relaxed) % 2 * 5
        );
        #[cfg(all(
            board_codec = "es8311",
            not(any(board_adc = "es7210", board_adc = "es7243e"))
        ))]
        log::info!(
            "audio: codec up at {I2S_RATE} Hz (microphone PGA {} dB + ADC {} dB, DAC -{}.{} dB)",
            MIC_PGA_DB.load(Relaxed),
            adc_gain_db(),
            DAC_ATT_HALF_DB.load(Relaxed) / 2,
            DAC_ATT_HALF_DB.load(Relaxed) % 2 * 5
        );
        #[cfg(not(any(board_codec = "es8311", board_adc = "es7210", board_adc = "es7243e")))]
        log::info!(
            "audio: up at {I2S_RATE} Hz (microphone {} dB, DAC -{}.{} dB)",
            adc_gain_db(),
            DAC_ATT_HALF_DB.load(Relaxed) / 2,
            DAC_ATT_HALF_DB.load(Relaxed) % 2 * 5
        );
        #[cfg(board_adc = "es7210")]
        log::info!(
            "audio: codec and ADC up at {I2S_RATE} Hz, {SLOTS} slots (microphone {} dB, reference {} dB, DAC -{}.{} dB)",
            adc_gain_db(),
            desc::ADC_REF_DB,
            DAC_ATT_HALF_DB.load(Relaxed) / 2,
            DAC_ATT_HALF_DB.load(Relaxed) % 2 * 5
        );
        Some(Run {
            tt,
            rt,
            chunk: [0; RX_DESC + FRAME],
            carry: 0,
            dec_mic: Resampler::new(MIC_PORT_RATE, MIC_RATE)?,
            dec_ref: Resampler::new(MIC_PORT_RATE, MIC_RATE)?,
            settle: MIC_SETTLE,
        })
    }

    async fn stop(&mut self, run: Run) {
        self.amp.set(false).await;
        #[cfg(board_amp = "aw88298")]
        let _ = self.amp_chip().power_down().await;
        #[cfg(board_amp = "aw87559")]
        let _ = self.amp_chip().set_enabled(false).await;
        #[cfg(any(board_codec = "es8311", board_codec = "es8388", board_codec = "es8156"))]
        let _ = self.codec().power_down().await;
        #[cfg(board_codec = "es8389")]
        let _ = self.codec().power_down(&mut Delay).await;
        #[cfg(any(board_adc = "es7210", board_adc = "es7243e"))]
        let _ = self.adc().power_down().await;
        self.stop_dma(run.tt, run.rt);
        self.supply.set(false).await;
        log::info!("audio: codec down");
    }
}

/// A frame of a DSP's link: the processed microphone in the left slot's top 16 bits (its own
/// reference: none).
#[cfg(board_codec = "dsp")]
#[inline(always)]
fn split(f: &[u8], _shift: u32) -> (i16, i16) {
    (i16::from_le_bytes([f[2], f[3]]), 0)
}

/// A frame of the receive ring: (microphone, reference).
#[cfg(not(any(board_mic = "i2s", board_mic = "pdm", board_codec = "dsp")))]
#[inline(always)]
fn split(f: &[u8], _shift: u32) -> (i16, i16) {
    (
        i16::from_le_bytes([f[2 * MIC_SLOT], f[2 * MIC_SLOT + 1]]),
        i16::from_le_bytes([f[2 * REF_SLOT], f[2 * REF_SLOT + 1]]),
    )
}

/// ... of an I2S MEMS microphone: its word's top 16 bits, `shift` bits further down.
#[cfg(board_mic = "i2s")]
#[inline(always)]
fn split(f: &[u8], shift: u32) -> (i16, i16) {
    let w = i32::from_le_bytes([f[0], f[1], f[2], f[3]]) >> (16 - shift);
    (w.clamp(i16::MIN as i32, i16::MAX as i32) as i16, 0)
}

/// ... of a PDM microphone: its sample, `shift` bits up.
#[cfg(board_mic = "pdm")]
#[inline(always)]
fn split(f: &[u8], shift: u32) -> (i16, i16) {
    let s = (i16::from_le_bytes([f[0], f[1]]) as i32) << shift;
    (s.clamp(i16::MIN as i32, i16::MAX as i32) as i16, 0)
}

/// The receive ring into the microphone queue (decimated), the speaker queue (or silence)
/// into the transmit ring.
fn pump(run: &mut Run) {
    // ---- receive
    if MIC_FRESH.swap(false, Relaxed) {
        run.dec_mic.reset();
        run.dec_ref.reset();
    }
    let mic_on = MIC_ON.load(Relaxed);
    // (an I2S or PDM microphone's gain: a shift, 6 dB a step)
    #[cfg(any(board_mic = "i2s", board_mic = "pdm"))]
    let shift = u32::from(adc_gain_db() / 6).min(15);
    #[cfg(not(any(board_mic = "i2s", board_mic = "pdm")))]
    let shift = 0;
    loop {
        let got = run.rt.pop(&mut run.chunk[run.carry..]);
        if got == 0 {
            break;
        }
        let have = run.carry + got;
        let whole = have - have % FRAME;
        if mic_on {
            let frames = whole / FRAME;
            let (mut l, mut r) = ([0i16; RX_DESC / FRAME + 1], [0i16; RX_DESC / FRAME + 1]);
            for (k, f) in run.chunk[..whole].chunks_exact(FRAME).enumerate() {
                (l[k], r[k]) = split(f, shift);
            }
            let mute = run.settle.min(frames);
            l[..mute].fill(0);
            let (mut m16, mut r16) = (
                [0i16; RX_DESC / FRAME * 2 / 3 + 4],
                [0i16; RX_DESC / FRAME * 2 / 3 + 4],
            );
            let (mut at, mut n) = (0, 0);
            while at < frames {
                let (c, p) = run.dec_mic.process(&l[at..frames], &mut m16[n..]);
                run.dec_ref.process(&r[at..frames], &mut r16[n..]);
                at += c;
                n += p;
                if c == 0 {
                    break;
                }
            }
            Q.lock(|q| {
                let mut q = q.borrow_mut();
                let k = q.mic.room().min(n);
                q.mic.push(&m16[..k]);
                q.reference.push(&r16[..k]);
                q.mic_lost += (n - k) as u32;
            });
            if n > 0 {
                MIC_DATA.signal(());
            }
        }
        run.settle -= run.settle.min(whole / FRAME);
        run.chunk.copy_within(whole..have, 0);
        run.carry = have - whole;
    }
    // ---- transmit
    let mut lead = TX_RING - run.tt.available_bytes();
    let mut room_made = false;
    while lead < MAX_LEAD {
        let want = MAX_LEAD - lead;
        let n = run.tt.push_with(|b| {
            let k = want.min(b.len());
            let b = &mut b[..k - k % TX_BPS];
            Q.lock(|q| {
                let mut q = q.borrow_mut();
                let mut s = [0i16; 256];
                let mut w = 0;
                while w < b.len() {
                    let k = q.spk.pop(&mut s[..((b.len() - w) / TX_BPS).min(256)]);
                    if k == 0 {
                        break;
                    }
                    for (o, v) in b[w..w + TX_BPS * k].chunks_exact_mut(TX_BPS).zip(&s[..k]) {
                        let [lo, hi] = v.to_le_bytes();
                        if TX_BPS == 2 {
                            (o[0], o[1]) = (lo, hi);
                        } else if TX_BPS == 4 {
                            // (a 32-bit word, the sample in the top half)
                            o.copy_from_slice(&[0, 0, lo, hi]);
                        } else {
                            // (both 32-bit slots, the sample in the top half)
                            o.copy_from_slice(&[0, 0, lo, hi, 0, 0, lo, hi]);
                        }
                    }
                    w += TX_BPS * k;
                }
                w
            })
        });
        if n == 0 {
            break;
        }
        room_made = true;
        lead += n;
    }
    // nothing more to play: keep the DMA fed with silence
    while lead < SILENCE_LEAD {
        let want = SILENCE_LEAD - lead;
        let n = run.tt.push_with(|b| {
            let k = want.min(b.len());
            let k = k - k % TX_BPS;
            b[..k].fill(0);
            k
        });
        if n == 0 {
            break;
        }
        lead += n;
    }
    TX_LEAD.store((lead / TX_BPS) as u32, Relaxed);
    if room_made {
        SPK_ROOM.signal(());
    }
}

/// The audio hardware's task (APP core): starts the codec when a stream opens, keeps both DMA
/// rings going while any is open, and stops it all when none has been for [`LINGER_MS`].
#[embassy_executor::task]
pub async fn engine_task(mut e: Engine) {
    #[cfg(board_codec = "dsp")]
    e.dsp_boot().await;
    loop {
        while !MIC_ON.load(Relaxed) && !SPK_ON.load(Relaxed) {
            WANT.wait().await;
        }
        STATE.store(STARTING, Relaxed);
        let Some(mut run) = e.start().await else {
            STATE.store(FAILED, Relaxed);
            while MIC_ON.load(Relaxed) || SPK_ON.load(Relaxed) {
                Timer::after(Duration::from_millis(50)).await;
            }
            STATE.store(STOPPED, Relaxed);
            continue;
        };
        STATE.store(RUNNING, Relaxed);
        let mut idle_since: Option<Instant> = None;
        let mut amp = false;
        let mut last = Instant::now();
        let mut adc_db = adc_gain_db();
        let failed = loop {
            let now = Instant::now();
            PUMP_GAP_MAX_US.fetch_max((now - last).as_micros() as u32, Relaxed);
            last = now;
            pump(&mut run);
            // a stream for a loud source opened or closed while the codec was up
            if adc_gain_db() != adc_db {
                adc_db = adc_gain_db();
                e.set_mic_gain(adc_db).await;
            }
            let spk = SPK_ON.load(Relaxed);
            if spk != amp {
                amp = spk;
                e.amp.set(amp).await;
                e.amp_i2c(amp).await;
            }
            if run.tt.is_done() || run.rt.is_done() {
                // a ring ran dry or full: start both again (the codec keeps its set-up)
                RESTARTS.fetch_add(1, Relaxed);
                log::warn!(
                    "audio: DMA stopped ({}): restarted",
                    if run.tt.is_done() {
                        "transmit ran dry"
                    } else {
                        "receive ring full"
                    }
                );
                let Run { tt, rt, .. } = run;
                e.stop_dma(tt, rt);
                let Some((tt, rt)) = e.start_dma() else {
                    break true;
                };
                run = Run {
                    tt,
                    rt,
                    chunk: [0; RX_DESC + FRAME],
                    carry: 0,
                    dec_mic: Resampler::new(MIC_PORT_RATE, MIC_RATE).unwrap(),
                    dec_ref: Resampler::new(MIC_PORT_RATE, MIC_RATE).unwrap(),
                    settle: 0,
                };
            }
            if MIC_ON.load(Relaxed) || spk {
                idle_since = None;
            } else if idle_since.get_or_insert_with(Instant::now).elapsed()
                >= Duration::from_millis(LINGER_MS)
            {
                // (a stream opened from here on waits for the next start)
                STATE.store(STOPPED, Relaxed);
                e.stop(run).await;
                break false;
            }
            Timer::after(Duration::from_millis(TICK_MS)).await;
        };
        if failed {
            STATE.store(FAILED, Relaxed);
            e.amp.set(false).await;
            e.amp_i2c(false).await;
            e.supply.set(false).await;
            while MIC_ON.load(Relaxed) || SPK_ON.load(Relaxed) {
                Timer::after(Duration::from_millis(50)).await;
            }
        }
        STATE.store(STOPPED, Relaxed);
    }
}

/// The DSP is booting (`dsp_boot`).
static DSP_BOOTING: AtomicBool = AtomicBool::new(cfg!(board_codec = "dsp"));

/// Wait until the engine runs (after a stream was opened).
async fn engine_up() -> Result<(), AudioError> {
    WANT.signal(());
    let t0 = Instant::now();
    loop {
        match STATE.load(Relaxed) {
            RUNNING => return Ok(()),
            FAILED => return Err(AudioError::Driver),
            // (a DSP boots for seconds once: a stream opened meanwhile waits for it)
            _ if t0.elapsed() > Duration::from_secs(2) && !DSP_BOOTING.load(Relaxed) => {
                return Err(AudioError::Driver);
            }
            _ => Timer::after(Duration::from_millis(5)).await,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// microphone

/// The microphone (16 kHz), with the speaker's reference.
pub struct Mic {
    lock: &'static DuplexLock,
}

impl Mic {
    pub(super) fn new(lock: &'static DuplexLock) -> Self {
        Self { lock }
    }
}

/// A running capture; dropping it releases the microphone (and the codec, if the speaker is
/// closed too).
pub struct MicCapture<'a> {
    _dev: &'a mut Mic,
    _lease: DuplexLease<'static>,
    opened: Instant,
    samples: u32,
    lost0: u32,
}

impl AudioIn for Mic {
    type Stream<'a> = MicCapture<'a>;

    async fn open(&mut self, rate_hz: u32) -> Result<MicCapture<'_>, AudioError> {
        self.open_with(rate_hz, false).await
    }

    async fn open_loud(&mut self, rate_hz: u32) -> Result<MicCapture<'_>, AudioError> {
        self.open_with(rate_hz, true).await
    }
}

impl Mic {
    async fn open_with(&mut self, rate_hz: u32, loud: bool) -> Result<MicCapture<'_>, AudioError> {
        if rate_hz != MIC_RATE {
            return Err(AudioError::UnsupportedRate);
        }
        let lease = self.lock.acquire(AudioDir::In)?;
        MIC_LOUD.store(loud, Relaxed);
        let lost0 = Q.lock(|q| {
            let mut q = q.borrow_mut();
            q.mic.clear();
            q.reference.clear();
            q.mic_lost
        });
        MIC_FRESH.store(true, Relaxed);
        PUMP_GAP_MAX_US.store(0, Relaxed);
        #[cfg(feature = "bringup")]
        crate::probe::callcap::mic_open(rate_hz);
        MIC_ON.store(true, Relaxed);
        if let Err(e) = engine_up().await {
            MIC_ON.store(false, Relaxed);
            MIC_LOUD.store(false, Relaxed);
            return Err(e);
        }
        Ok(MicCapture {
            _dev: self,
            _lease: lease,
            opened: Instant::now(),
            samples: 0,
            lost0,
        })
    }
}

impl MicCapture<'_> {
    async fn take(
        &mut self,
        mic: &mut [i16],
        mut spk: Option<&mut [i16]>,
    ) -> Result<usize, AudioError> {
        if mic.is_empty() {
            return Ok(0);
        }
        loop {
            let n = Q.lock(|q| {
                let mut q = q.borrow_mut();
                let n = mic.len().min(q.mic.len);
                q.mic.pop(&mut mic[..n]);
                match spk.as_deref_mut() {
                    Some(spk) => {
                        q.reference.pop(&mut spk[..n]);
                    }
                    None => {
                        let mut skip = [0i16; 64];
                        let mut left = n;
                        while left > 0 {
                            let k = left.min(64);
                            q.reference.pop(&mut skip[..k]);
                            left -= k;
                        }
                    }
                }
                n
            });
            if n > 0 {
                self.samples += n as u32;
                // (bring-up: `inject` adds a recording to what the microphone heard)
                #[cfg(feature = "bringup")]
                if crate::probe::clip::mix(&mut mic[..n]) {
                    crate::probe::clip::ONSET
                        .store(tap::len(), core::sync::atomic::Ordering::Relaxed);
                    crate::probe::callcap::onset();
                }
                #[cfg(feature = "bringup")]
                tap::note(&mic[..n], spk.as_deref().map(|s| &s[..n]));
                #[cfg(feature = "bringup")]
                crate::probe::callcap::audio(&mic[..n], spk.as_deref().map(|s| &s[..n]));
                return Ok(n);
            }
            if STATE.load(Relaxed) != RUNNING {
                return Err(AudioError::Driver);
            }
            // (a period of the engine brings 4 ms; nothing in 200 ms means it has stopped)
            if with_timeout(Duration::from_millis(200), MIC_DATA.wait())
                .await
                .is_err()
            {
                log::warn!("mic: no samples for 200 ms");
                return Err(AudioError::Driver);
            }
        }
    }
}

impl MicStream for MicCapture<'_> {
    async fn read(&mut self, buf: &mut [i16]) -> Result<usize, AudioError> {
        self.take(buf, None).await
    }

    async fn read_with_ref(
        &mut self,
        mic: &mut [i16],
        spk: &mut [i16],
    ) -> Result<usize, AudioError> {
        let n = mic.len().min(spk.len());
        self.take(&mut mic[..n], Some(&mut spk[..n])).await
    }
}

impl Drop for MicCapture<'_> {
    fn drop(&mut self) {
        MIC_ON.store(false, Relaxed);
        MIC_LOUD.store(false, Relaxed);
        let lost = Q.lock(|q| q.borrow().mic_lost) - self.lost0;
        log::info!(
            "mic: {} ms of sound in {} ms; {} samples lost at a full queue; DMA restarts so far {}; longest engine gap {} ms",
            self.samples / (MIC_RATE / 1000),
            self.opened.elapsed().as_millis(),
            lost,
            RESTARTS.load(Relaxed),
            PUMP_GAP_MAX_US.load(Relaxed) / 1000
        );
    }
}

// ---------------------------------------------------------------------------------------------
// speaker

/// The speaker (16 or 24 kHz).
pub struct Speaker {
    lock: &'static DuplexLock,
    /// 0..=100
    volume: u8,
}

impl Speaker {
    pub(super) fn new(lock: &'static DuplexLock) -> Self {
        Self { lock, volume: 60 }
    }
}

/// A running playback; dropping it releases the speaker (what is still queued is dropped).
pub struct SpeakerPlay<'a> {
    _dev: &'a mut Speaker,
    _lease: DuplexLease<'static>,
    /// The stream's rate to the I2S rate.
    up: Resampler,
    /// The volume and the peak limiter (it delays the sound by [`DELAY`] samples).
    lim: VolumeLimiter,
    /// Samples are inside the resampler's and the limiter's delay lines.
    held: bool,
    rate: u32,
    opened: Instant,
    samples: u32,
}

impl AudioOut for Speaker {
    type Stream<'a> = SpeakerPlay<'a>;

    async fn open(&mut self, rate_hz: u32) -> Result<SpeakerPlay<'_>, AudioError> {
        let up = Resampler::new(rate_hz, I2S_RATE).ok_or(AudioError::UnsupportedRate)?;
        if !super::CAPS.audio.speaker_rates.contains(&rate_hz) {
            return Err(AudioError::UnsupportedRate);
        }
        let lease = self.lock.acquire(AudioDir::Out)?;
        Q.lock(|q| q.borrow_mut().spk.clear());
        SPK_ON.store(true, Relaxed);
        if let Err(e) = engine_up().await {
            SPK_ON.store(false, Relaxed);
            return Err(e);
        }
        Ok(SpeakerPlay {
            _lease: lease,
            up,
            lim: VolumeLimiter::new(I2S_RATE, volume::gain_q12(self.volume)),
            held: false,
            rate: rate_hz,
            opened: Instant::now(),
            samples: 0,
            _dev: self,
        })
    }

    fn set_volume(&mut self, percent: u8) {
        self.volume = percent.min(100);
    }
}

impl SpeakerPlay<'_> {
    /// Queue samples at the I2S rate; waits for room.
    async fn queue(&mut self, mut s: &[i16]) -> Result<(), AudioError> {
        while !s.is_empty() {
            let n = Q.lock(|q| q.borrow_mut().spk.push(s));
            s = &s[n..];
            if s.is_empty() {
                break;
            }
            if STATE.load(Relaxed) != RUNNING {
                return Err(AudioError::Driver);
            }
            // (the engine makes room every 4 ms while the ring drains)
            let _ = with_timeout(Duration::from_millis(100), SPK_ROOM.wait()).await;
        }
        Ok(())
    }
}

impl SpeakerStream for SpeakerPlay<'_> {
    async fn write(&mut self, pcm: &[i16]) -> Result<(), AudioError> {
        self.held |= !pcm.is_empty();
        self.samples += pcm.len() as u32;
        let mut at = 0;
        while at < pcm.len() {
            let mut out = [0i16; 200];
            let (c, p) = self
                .up
                .process(&pcm[at..(at + 128).min(pcm.len())], &mut out);
            at += c;
            self.lim.process(&mut out[..p]);
            self.queue(&out[..p]).await?;
            if c == 0 && p == 0 {
                break;
            }
        }
        Ok(())
    }

    async fn drain(&mut self) -> Result<(), AudioError> {
        // the resampler's and the limiter's delay lines hold the last samples: silence pushes
        // them out
        if self.held {
            let samples = self.samples;
            self.write(&[0; DELAY + 32]).await?;
            (self.samples, self.held) = (samples, false);
        }
        let t0 = Instant::now();
        while Q.lock(|q| q.borrow().spk.len) > 0 {
            if STATE.load(Relaxed) != RUNNING || t0.elapsed() > Duration::from_secs(2) {
                return Err(AudioError::Driver);
            }
            Timer::after(Duration::from_millis(TICK_MS)).await;
        }
        // what is in the ring now plays within its lead
        let lead_ms = TX_LEAD.load(Relaxed) as u64 * 1000 / I2S_RATE as u64;
        Timer::after(Duration::from_millis(lead_ms + 2 * TICK_MS)).await;
        Ok(())
    }
}

impl Drop for SpeakerPlay<'_> {
    fn drop(&mut self) {
        SPK_ON.store(false, Relaxed);
        Q.lock(|q| q.borrow_mut().spk.clear());
        log::info!(
            "speaker: {} ms of sound at {} Hz in {} ms",
            self.samples as u64 * 1000 / self.rate as u64,
            self.rate,
            self.opened.elapsed().as_millis()
        );
    }
}

/// Bring-up (`sonicself`): play `pcm` (24 kHz) at `volume` while a microphone stream (the sound
/// receiver's) is open, beside the station's speaker stream, which stays closed: the board's
/// own speaker as the phone in an acoustic test of the receiver. Returns the samples played.
#[cfg(feature = "bringup")]
pub async fn bringup_play(pcm: impl Iterator<Item = i16>, volume: u8) -> usize {
    if STATE.load(Relaxed) != RUNNING || SPK_ON.load(Relaxed) {
        log::warn!("audio: bring-up play: needs an open microphone and a closed speaker");
        return 0;
    }
    Q.lock(|q| q.borrow_mut().spk.clear());
    SPK_ON.store(true, Relaxed);
    let mut lim = VolumeLimiter::new(I2S_RATE, volume::gain_q12(volume));
    let mut n = 0;
    let mut pcm = pcm.chain(core::iter::repeat_n(0, DELAY + 32));
    'feed: loop {
        let mut b = [0i16; 256];
        let k = b.iter_mut().zip(&mut pcm).map(|(o, s)| *o = s).count();
        if k == 0 {
            break;
        }
        lim.process(&mut b[..k]);
        let mut s = &b[..k];
        while !s.is_empty() {
            s = &s[Q.lock(|q| q.borrow_mut().spk.push(s))..];
            if STATE.load(Relaxed) != RUNNING {
                break 'feed;
            }
            if !s.is_empty() {
                let _ = with_timeout(Duration::from_millis(100), SPK_ROOM.wait()).await;
            }
        }
        n += k;
    }
    while Q.lock(|q| q.borrow().spk.len) > 0 && STATE.load(Relaxed) == RUNNING {
        Timer::after(Duration::from_millis(TICK_MS)).await;
    }
    let lead_ms = TX_LEAD.load(Relaxed) as u64 * 1000 / I2S_RATE as u64;
    Timer::after(Duration::from_millis(lead_ms + 2 * TICK_MS)).await;
    SPK_ON.store(false, Relaxed);
    n
}

// ---------------------------------------------------------------------------------------------
// bring-up: what the microphone stream hands out (microphone and reference, before the echo
// control), for the console's echo measurements

#[cfg(feature = "bringup")]
pub mod tap {
    use alloc::vec::Vec;
    use core::cell::RefCell;

    use embassy_sync::blocking_mutex::{Mutex, raw::CriticalSectionRawMutex as Cs};

    /// (microphone, reference) pairs, interleaved; recording while the capacity allows.
    static BUF: Mutex<Cs, RefCell<Option<Vec<i16>>>> = Mutex::new(RefCell::new(None));

    /// Record the next `samples` pairs.
    pub fn arm(samples: usize) -> bool {
        let mut v = Vec::new();
        if v.try_reserve_exact(2 * samples).is_err() {
            return false;
        }
        BUF.lock(|b| *b.borrow_mut() = Some(v));
        true
    }

    pub fn take() -> Vec<i16> {
        BUF.lock(|b| b.borrow_mut().take()).unwrap_or_default()
    }

    /// Pairs recorded so far.
    pub fn len() -> usize {
        BUF.lock(|b| b.borrow().as_ref().map_or(0, |v| v.len() / 2))
    }

    pub(super) fn note(mic: &[i16], reference: Option<&[i16]>) {
        BUF.lock(|b| {
            if let Some(v) = b.borrow_mut().as_mut() {
                for (k, &m) in mic.iter().enumerate() {
                    if v.len() + 2 > v.capacity() {
                        break;
                    }
                    v.push(m);
                    v.push(reference.map_or(0, |r| r[k]));
                }
            }
        });
    }
}

/// The microphone driver's numbers for the console (`rec`, `mic`, `hear`): the overruns are the
/// audio engine's DMA restarts; there is no raw view in front of a DC blocker on this board.
#[cfg(feature = "bringup")]
pub mod micdbg {
    use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

    pub use super::RESTARTS as OVERRUNS;
    pub static GAP_MAX_MS: AtomicU32 = AtomicU32::new(0);

    pub struct Raw {
        pub n: u32,
        pub reads: u32,
        pub read_max: u32,
        pub min: i32,
        pub max: i32,
        pub sum: i64,
        pub head: [u8; 32],
    }

    pub fn reset() {
        GAP_MAX_MS.store(0, Relaxed);
    }

    pub fn get() -> Raw {
        Raw {
            n: 0,
            reads: 0,
            read_max: 0,
            min: 0,
            max: 0,
            sum: 0,
            head: [0; 32],
        }
    }
}
