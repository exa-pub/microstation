//! Audio on an ESP32: a PDM microphone on one I2S (the only one with the PDM filter), an I2S
//! amplifier on the other, the amplifier's enable on the PMIC. The microphone's PDM clock and the
//! speaker's word select are one pin: both drivers are built on it once, and the GPIO matrix
//! routes it to one of them at a time, so audio runs in one direction at a time.
#[cfg(feature = "bringup")]
use core::sync::atomic::Ordering::Relaxed;

use audiokit::volume::{self, DELAY, VolumeLimiter};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::{
    Async,
    dma::{DmaRxStreamBuf, DmaTxStreamBuf},
    gpio::{AnyPin, Pin},
    i2s::master::{
        Channels, DataFormat, I2s, I2sRx, I2sRxDmaTransfer, I2sTx, I2sTxDmaTransfer, PdmConfig,
        PdmRxConfig, PdmSlotMode, TdmConfig,
    },
    peripherals::{DMA_I2S0, DMA_I2S1, GPIO, I2S0, I2S1},
    time::Rate,
};
use station::platform::{
    AudioDir, AudioError, AudioIn, AudioOut, DuplexLease, DuplexLock, MicStream, SpeakerStream,
};

use super::{desc, lines::Switch};

/// The microphone's rate, and the speaker's when nothing else is asked for.
#[cfg(not(shared))]
pub const AUDIO_RATE: u32 = super::CAPS.audio.mic_rates[0];
#[cfg(shared)]
pub const AUDIO_RATE: u32 = desc::MIC_RATE;
/// bytes per DMA descriptor of the microphone ring: 10 ms of 16-bit mono
const MIC_CHUNK: usize = AUDIO_RATE as usize / 100 * 2;
/// Descriptors of the microphone ring: 320 ms. Measured on the board: with the UI on the same
/// core, showing the sound receiver's screen keeps the audio task waiting for 150 ms (100 ms for
/// the QR code, 47 ms for the frame), and a ring of 160 ms overran every time.
const MIC_RING: usize = 32;
/// Bytes dropped when a capture starts: 10 ms. The PDM filter starts with a burst of eight
/// samples up to a quarter of full scale (measured: -8771, -319, 3270, -7721, 650, ...).
const MIC_SETTLE: usize = MIC_CHUNK;
/// Bytes per DMA descriptor of the speaker ring: 128 stereo 16-bit frames, one block of the
/// audio task (5.3 ms at 24 kHz). esp-hal links a descriptor to the running chain only once it
/// is full, and on the board a link made while the DMA is close to the chain's end is not
/// followed: the transfer ends with data queued and the restart drops it. Descriptors of 21 ms,
/// filled 20 ms at a time, did that at the end of every answer of a call and at the start of
/// about half (up to 85 ms of speech lost); one-block descriptors are linked long before the
/// DMA gets near them.
const SPK_CHUNK: usize = 512;
/// Descriptors of the speaker ring: 85 ms at 24 kHz, 128 ms at 16 kHz.
const SPK_RING: usize = 16;

/// The peripherals of the audio path.
pub struct Parts {
    pub mic_i2s: I2S0<'static>,
    pub mic_dma: DMA_I2S0<'static>,
    pub spk_i2s: I2S1<'static>,
    pub spk_dma: DMA_I2S1<'static>,
    pub pins: Pins,
}

pub struct Pins {
    /// The microphone's clock, also the speaker's word select.
    pub clk: AnyPin<'static>,
    pub din: AnyPin<'static>,
    pub bclk: AnyPin<'static>,
    pub dout: AnyPin<'static>,
}

/// What the board runs on the APP core besides the station's tasks: nothing.
pub struct AppCore;

/// Start the board's tasks on the APP core's executor (none here).
pub fn spawn_app_core(_spawner: embassy_executor::Spawner, _parts: AppCore) {}

/// Which peripheral drives the shared pin (`GPIO_FUNCn_OUT_SEL_CFG`), read after building its
/// driver.
#[derive(Clone, Copy)]
struct Route {
    pin: u8,
    signal: u32,
}

impl Route {
    fn of(pin: u8) -> Self {
        let signal = GPIO::regs().func_out_sel_cfg(pin as usize).read().bits();
        Self { pin, signal }
    }

    /// Give the pin to that driver.
    fn take(self) {
        GPIO::regs()
            .func_out_sel_cfg(self.pin as usize)
            .write(|w| unsafe { w.bits(self.signal) });
    }
}

/// Both drivers, built once; only one of them is routed to the shared pin at any time.
/// `amp`: the amplifier's enable for each direction (the microphone switches it off).
pub(super) fn init(
    p: Parts,
    amp: [desc::AmpLine; 2],
    lock: &'static DuplexLock,
) -> (Mic, Speaker, AppCore) {
    let [amp_mic, amp_spk] = amp;
    let Pins { clk, din, bclk, dout } = p.pins;
    let shared = clk.number();
    // SAFETY: the two drivers never drive it at the same time: `Route::take` gives it to one of
    // them before a stream opens
    let ws = unsafe { clk.clone_unchecked() };
    // Microphone: PDM RX (the controller with the PDM->PCM filter). Clock 64 x fs.
    let rx = I2s::new_pdm(
        p.mic_i2s,
        p.mic_dma,
        PdmConfig::rx_only(PdmRxConfig::new_pcm_default(
            Rate::from_hz(AUDIO_RATE),
            PdmSlotMode::Mono,
        )),
    )
    .unwrap()
    .into_async()
    .i2s_rx
    .with_clk(clk)
    .with_din(din)
    .build();
    let route_mic = Route::of(shared);
    // Speaker: TX, stereo frames with the sample in both slots (no half-word order to get
    // wrong in the 16-bit dual FIFO layout; the NS4168 picks a slot by its CTRL pin).
    let tx = I2s::new(
        p.spk_i2s,
        p.spk_dma,
        TdmConfig::new_tdm_philips()
            .with_sample_rate(Rate::from_hz(AUDIO_RATE))
            .with_data_format(DataFormat::Data16Channel16)
            .with_channels(Channels::STEREO),
    )
    .unwrap()
    .into_async()
    .i2s_tx
    .with_bclk(bclk)
    .with_ws(ws)
    .with_dout(dout)
    .build();
    let route_spk = Route::of(shared);
    let mic = Mic {
        rx: Some(rx),
        buf: Some(esp_hal::dma_rx_stream_buffer!(
            MIC_RING * MIC_CHUNK,
            MIC_CHUNK
        )),
        amp: amp_mic,
        lock,
        route: route_mic,
    };
    let speaker = Speaker {
        tx: Some(tx),
        buf: Some(esp_hal::dma_tx_stream_buffer!(SPK_RING * SPK_CHUNK, SPK_CHUNK)),
        amp: amp_spk,
        lock,
        route: route_spk,
        volume: 60,
        rate: AUDIO_RATE,
        base_div: speaker_base_div(),
    };
    (mic, speaker, AppCore)
}

/// The speaker's master clock divider as the driver set it up for [`AUDIO_RATE`]:
/// (numerator, denominator) of `N + b/a`.
fn speaker_base_div() -> (u32, u32) {
    let c = I2S1::regs().clkm_conf().read();
    let a = (c.clkm_div_a().bits() as u32).max(1);
    (
        c.clkm_div_num().bits() as u32 * a + c.clkm_div_b().bits() as u32,
        a,
    )
}

/// Set the speaker's sample rate. esp-hal 1.2 fixes the rate of an ESP32 I2S controller when
/// the driver is built; the bit clock is the master clock divided by a constant, and the master
/// clock is 160 MHz / (N + b/a), so another rate is the same divider scaled.
fn set_speaker_clock(base: (u32, u32), rate_hz: u32) {
    fn gcd(a: u32, b: u32) -> u32 {
        if b == 0 { a } else { gcd(b, a % b) }
    }
    // base * AUDIO_RATE / rate_hz, in hundreds of hertz to stay inside 32 bits
    let (num, den) = (base.0 * (AUDIO_RATE / 100), base.1 * (rate_hz / 100));
    let n = num / den;
    let (mut b, mut a) = (num % den, den);
    let g = gcd(b, a).max(1);
    (b, a) = (b / g, a / g);
    if a > 63 {
        // the fraction has six bits: the nearest one
        b = (b * 63 + a / 2) / a;
        a = 63;
    }
    I2S1::regs()
        .clkm_conf()
        .modify(|_, w| unsafe {
            w.clkm_div_num().bits(n as u8);
            w.clkm_div_b().bits(b as u8);
            w.clkm_div_a().bits(a.max(1) as u8)
        });
    log::info!("speaker: {rate_hz} Hz (clock divider {n} + {b}/{a})");
}

/// The PDM microphone.
pub struct Mic {
    rx: Option<I2sRx<'static, Async>>,
    buf: Option<DmaRxStreamBuf>,
    amp: desc::AmpLine,
    lock: &'static DuplexLock,
    /// The shared pin's route to the microphone's I2S (PDM clock)
    route: Route,
}

/// A running capture; dropping it stops the DMA transfer and releases the audio lease.
pub struct MicCapture<'a> {
    dev: &'a mut Mic,
    t: Option<I2sRxDmaTransfer<'static, Async, DmaRxStreamBuf>>,
    _lease: DuplexLease<'static>,
    /// DC blocker state (the PDM microphone has an offset of about -2000 that drifts): the
    /// previous input, and the output with eight fraction bits.
    x1: i32,
    y1: i32,
    /// When samples were last delivered, and the longest time between two deliveries since
    /// the capture (re)started: how long the reader was away when the ring overran.
    last: Instant,
    gap_max_ms: u32,
    /// Restarts in a row that delivered nothing.
    dry: u8,
    /// Bytes still to drop after a (re)start (see [`MIC_SETTLE`]).
    skip: usize,
    /// One descriptor's worth of the ring, and what of it has not been delivered yet. The
    /// ring is only ever read a whole descriptor at a time: esp-hal 1.2.3's
    /// `DmaRxStreamBufView::peek` returns the wrong bytes of the last descriptor of the ring
    /// when a read has stopped inside it (it ignores the offset), which a reader that asks for
    /// 128 samples at a time hits once per turn of the ring.
    carry: [u8; MIC_CHUNK],
    carry_at: usize,
    carry_len: usize,
}

impl AudioIn for Mic {
    type Stream<'a> = MicCapture<'a>;

    async fn open(&mut self, rate_hz: u32) -> Result<MicCapture<'_>, AudioError> {
        if rate_hz != AUDIO_RATE {
            return Err(AudioError::UnsupportedRate);
        }
        let lease = self.lock.acquire(AudioDir::In)?;
        let (Some(rx), Some(buf)) = (self.rx.take(), self.buf.take()) else {
            return Err(AudioError::Busy);
        };
        self.amp.set(false).await;
        self.route.take();
        match rx.read(buf) {
            Ok(t) => Ok(MicCapture {
                dev: self,
                t: Some(t),
                _lease: lease,
                x1: 0,
                y1: 0,
                last: Instant::now(),
                gap_max_ms: 0,
                dry: 0,
                skip: MIC_SETTLE,
                carry: [0; MIC_CHUNK],
                carry_at: 0,
                carry_len: 0,
            }),
            Err((e, rx, buf)) => {
                log::warn!("mic: start: {e:?}");
                self.rx = Some(rx);
                self.buf = Some(buf);
                Err(AudioError::Driver)
            }
        }
    }
}

impl MicStream for MicCapture<'_> {
    async fn read(&mut self, out: &mut [i16]) -> Result<usize, AudioError> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if self.carry_at < self.carry_len {
                let data = &self.carry[self.carry_at..self.carry_len];
                let n = out.len().min(data.len() / 2);
                for (o, s) in out.iter_mut().zip(data.chunks_exact(2)) {
                    let x = i16::from_le_bytes([s[0], s[1]]) as i32;
                    // y[n] = x[n] - x[n-1] + (1 - 1/256) y[n-1]: a 10 Hz high-pass at 16 kHz.
                    // The state keeps eight fraction bits: in whole samples the decay term
                    // `y >> 8` is zero for every y in 0..=255, and the output then sits on a
                    // DC level of up to 255 for ever (measured on the board: +54 to +140,
                    // more than the room's noise).
                    let y = self.y1 - (self.y1 >> 8) + ((x - self.x1) << 8);
                    self.x1 = x;
                    self.y1 = y;
                    *o = (y >> 8).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                }
                self.carry_at += 2 * n;
                #[cfg(feature = "bringup")]
                crate::probe::clip::mix(&mut out[..n]);
                return Ok(n);
            }
            let t = self.t.as_mut().ok_or(AudioError::Driver)?;
            let n = t.pop(&mut self.carry) & !3;
            if n > 0 {
                // In its 16-bit single-channel mode the ESP32's I2S receiver packs two samples
                // into each 32-bit FIFO word with the earlier one in the upper half: read as
                // little-endian 16-bit words they arrive in swapped pairs (s1 s0 s3 s2 ...).
                // Measured on the board with a 3 kHz tone: the odd samples lagged the even
                // ones by 135 degrees (two sample periods), and the recording held more of
                // the mirror image at 8 kHz - f than of the tone. That mirror image is what
                // made the sound receiver decode every other symbol wrongly.
                for w in self.carry[..n].chunks_exact_mut(4) {
                    w.swap(0, 2);
                    w.swap(1, 3);
                }
                #[cfg(feature = "bringup")]
                micdbg::note(&self.carry[..n]);
                let now = Instant::now();
                self.gap_max_ms = self.gap_max_ms.max((now - self.last).as_millis() as u32);
                #[cfg(feature = "bringup")]
                micdbg::GAP_MAX_MS.fetch_max((now - self.last).as_millis() as u32, Relaxed);
                self.last = now;
                self.dry = 0;
                self.carry_len = n;
                self.carry_at = self.skip.min(n);
                if self.skip > 0 {
                    self.skip -= self.carry_at;
                    if let Some(s) = self.carry[..n].chunks_exact(2).nth(self.carry_at / 2) {
                        // the DC blocker starts at the first sample that counts: no step
                        self.x1 = i16::from_le_bytes([s[0], s[1]]) as i32;
                        self.y1 = 0;
                    }
                }
                continue;
            }
            // A descriptor is 10 ms. No event in ten times that: the "ring is full" event was
            // lost (esp-hal 1.2.3 clears every DMA event when a wait ends, also one that
            // arrived a moment after it looked), or the clock is not running. Either way:
            // start again, as after an overrun.
            let e = match embassy_time::with_timeout(
                Duration::from_millis(100),
                t.wait_for_available_async(),
            )
            .await
            {
                Ok(Ok(())) => continue,
                Ok(Err(e)) => e,
                Err(_) => esp_hal::dma::DmaError::Overflow,
            };
            // The ring ran full: its reader was away for longer than it holds, and the DMA has
            // stopped at the end of its list (everything it had recorded has been delivered
            // above). That is a gap in the recording, not a broken microphone: start the
            // transfer again. (First seen on hardware: the audio task shares its core with the
            // UI, which is busy for 150 ms when it shows the sound receiver's QR code.)
            if self.dry >= 3 {
                log::warn!("mic: {e:?} again right after a restart: giving up");
                return Err(AudioError::Driver);
            }
            self.dry += 1;
            let Some(t) = self.t.take() else {
                return Err(AudioError::Driver);
            };
            let (rx, buf) = t.stop();
            match rx.read(buf) {
                Ok(t) => self.t = Some(t),
                Err((e, rx, buf)) => {
                    log::warn!("mic: restart: {e:?}");
                    self.dev.rx = Some(rx);
                    self.dev.buf = Some(buf);
                    return Err(AudioError::Driver);
                }
            }
            #[cfg(feature = "bringup")]
            micdbg::OVERRUNS.fetch_add(1, Relaxed);
            log::warn!(
                "mic: overrun (the reader was away for {} ms; the ring holds {} ms): capture restarted",
                self.gap_max_ms,
                MIC_RING * MIC_CHUNK / 32
            );
            self.gap_max_ms = 0;
            self.last = Instant::now();
            self.skip = MIC_SETTLE;
        }
    }
}

impl Drop for MicCapture<'_> {
    fn drop(&mut self) {
        if let Some(t) = self.t.take() {
            let (rx, buf) = t.stop();
            self.dev.rx = Some(rx);
            self.dev.buf = Some(buf);
        }
    }
}

/// What the driver delivered, in front of the DC blocker (for the bring-up console's `mic`).
#[cfg(feature = "bringup")]
pub mod micdbg {
    use core::sync::atomic::{AtomicI32, AtomicU8, AtomicU32, Ordering::Relaxed};

    static N: AtomicU32 = AtomicU32::new(0);
    static READS: AtomicU32 = AtomicU32::new(0);
    static READ_MAX: AtomicU32 = AtomicU32::new(0);
    static MIN: AtomicI32 = AtomicI32::new(i32::MAX);
    static MAX: AtomicI32 = AtomicI32::new(i32::MIN);
    static SUM: portable_atomic::AtomicI64 = portable_atomic::AtomicI64::new(0);
    static HEAD: [AtomicU8; 32] = [const { AtomicU8::new(0) }; 32];
    /// Overruns since boot, and the longest time between two reads of the ring (ms).
    pub static OVERRUNS: AtomicU32 = AtomicU32::new(0);
    pub static GAP_MAX_MS: AtomicU32 = AtomicU32::new(0);

    pub struct Raw {
        pub n: u32,
        pub reads: u32,
        pub read_max: u32,
        pub min: i32,
        pub max: i32,
        pub sum: i64,
        /// the bytes of words 256..272 as the DMA delivered them
        pub head: [u8; 32],
    }

    pub fn reset() {
        N.store(0, Relaxed);
        READS.store(0, Relaxed);
        READ_MAX.store(0, Relaxed);
        MIN.store(i32::MAX, Relaxed);
        MAX.store(i32::MIN, Relaxed);
        SUM.store(0, Relaxed);
    }

    pub fn get() -> Raw {
        let mut head = [0u8; 32];
        for (d, s) in head.iter_mut().zip(HEAD.iter()) {
            *d = s.load(Relaxed);
        }
        Raw {
            n: N.load(Relaxed),
            reads: READS.load(Relaxed),
            read_max: READ_MAX.load(Relaxed),
            min: MIN.load(Relaxed),
            max: MAX.load(Relaxed),
            sum: SUM.load(Relaxed),
            head,
        }
    }

    pub(super) fn note(raw: &[u8]) {
        READS.fetch_add(1, Relaxed);
        READ_MAX.fetch_max(raw.len() as u32, Relaxed);
        let (mut min, mut max, mut sum) = (i32::MAX, i32::MIN, 0i64);
        let at = N.load(Relaxed);
        for (i, s) in raw.chunks_exact(2).enumerate() {
            let x = i16::from_le_bytes([s[0], s[1]]) as i32;
            min = min.min(x);
            max = max.max(x);
            sum += x as i64;
            let k = at as usize + i;
            if (256..272).contains(&k) {
                HEAD[(k - 256) * 2].store(s[0], Relaxed);
                HEAD[(k - 256) * 2 + 1].store(s[1], Relaxed);
            }
        }
        N.fetch_add(raw.len() as u32 / 2, Relaxed);
        MIN.fetch_min(min, Relaxed);
        MAX.fetch_max(max, Relaxed);
        SUM.fetch_add(sum, Relaxed);
    }
}

/// The I2S speaker.
pub struct Speaker {
    tx: Option<I2sTx<'static, Async>>,
    buf: Option<DmaTxStreamBuf>,
    amp: desc::AmpLine,
    lock: &'static DuplexLock,
    /// The shared pin's route to the speaker's I2S (word select)
    route: Route,
    /// 0..=100
    volume: u8,
    /// What the I2S clock is set to.
    rate: u32,
    /// The clock divider for [`AUDIO_RATE`] (see [`set_speaker_clock`]).
    base_div: (u32, u32),
}

enum SpkState {
    /// Collecting the first ring-full: the transfer starts with data in the ring, or it would
    /// play its whole length of silence first.
    Filling(I2sTx<'static, Async>, DmaTxStreamBuf),
    Running(I2sTxDmaTransfer<'static, Async, DmaTxStreamBuf>),
    Broken,
}

/// A running playback; dropping it stops the transfer, switches the amplifier off (at the
/// next audio operation) and releases the audio lease.
pub struct SpeakerPlay<'a> {
    dev: &'a mut Speaker,
    st: SpkState,
    _lease: DuplexLease<'static>,
    /// The volume and the peak limiter that lets it go above unity gain (it delays the sound
    /// by [`DELAY`] samples).
    lim: VolumeLimiter,
    /// Samples are inside the limiter's delay line: `drain` pushes them out.
    held: bool,
    /// When the last queued frame will have left the speaker.
    end: Instant,
    /// Frames pushed into the current descriptor (only whole descriptors are queued).
    partial: usize,
    /// Sample rate of this playback.
    rate: u32,
    /// Something is in the ring that has not been started yet. (A `DmaTxStreamBuf` that
    /// nothing was pushed into counts as full for esp-hal: starting it plays the previous
    /// sound's last 128 ms.)
    queued: bool,
    /// For the log line when the playback ends: when it opened, samples taken, and how often
    /// and for how long the ring ran dry before the next samples came (what is heard as a gap).
    opened: Instant,
    samples: u32,
    dry: u32,
    dry_ms: u32,
    dry_max_ms: u32,
}

impl AudioOut for Speaker {
    type Stream<'a> = SpeakerPlay<'a>;

    async fn open(&mut self, rate_hz: u32) -> Result<SpeakerPlay<'_>, AudioError> {
        // (a call is 24 kHz on the wire and is played as it arrives:
        // docs/decisions/call-audio-rates.md)
        if !super::caps().audio.speaker_rates.contains(&rate_hz) {
            return Err(AudioError::UnsupportedRate);
        }
        let lease = self.lock.acquire(AudioDir::Out)?;
        let (Some(tx), Some(buf)) = (self.tx.take(), self.buf.take()) else {
            return Err(AudioError::Busy);
        };
        if rate_hz != self.rate {
            // the I2S clock follows the stream (nothing is being sent between playbacks)
            set_speaker_clock(self.base_div, rate_hz);
            self.rate = rate_hz;
        }
        // a stream buffer that has been used remembers its fill level: rebuild it
        let (descriptors, storage) = buf.split();
        let buf = DmaTxStreamBuf::new(descriptors, storage).map_err(|_| AudioError::Driver)?;
        self.route.take();
        self.amp.set(true).await;
        Ok(SpeakerPlay {
            st: SpkState::Filling(tx, buf),
            _lease: lease,
            // the service's speech is mastered well below full scale (speech at about -20
            // dBFS RMS): the curve reaches +12 dB at 100 % (unity at 63 %), the limiter keeps
            // the peaks below full scale (audiokit::volume)
            lim: VolumeLimiter::new(rate_hz, volume::gain_q12(self.volume)),
            held: false,
            end: Instant::now(),
            partial: 0,
            rate: rate_hz,
            queued: false,
            opened: Instant::now(),
            samples: 0,
            dry: 0,
            dry_ms: 0,
            dry_max_ms: 0,
            dev: self,
        })
    }

    fn set_volume(&mut self, percent: u8) {
        self.volume = percent.min(100);
    }
}

impl SpeakerPlay<'_> {
    fn start(&mut self) -> Result<(), AudioError> {
        match core::mem::replace(&mut self.st, SpkState::Broken) {
            SpkState::Filling(tx, buf) => match tx.write(buf) {
                Ok(t) => {
                    self.st = SpkState::Running(t);
                    Ok(())
                }
                Err((e, tx, buf)) => {
                    log::warn!("speaker: start: {e:?}");
                    self.dev.tx = Some(tx);
                    self.dev.buf = Some(buf);
                    Err(AudioError::Driver)
                }
            },
            other => {
                self.st = other;
                Ok(())
            }
        }
    }

    /// The stream ran dry (nothing was written for longer than the ring holds: a pause in a
    /// call, an interrupted answer) or the transfer stalled. A streaming DMA transfer does not
    /// pick up again by itself once it has reached the end of its list: stop it; the next
    /// samples start a new one.
    fn rewind(&mut self) -> Result<(), AudioError> {
        match core::mem::replace(&mut self.st, SpkState::Broken) {
            SpkState::Running(t) => {
                let (tx, buf) = t.stop();
                let (descriptors, storage) = buf.split();
                match DmaTxStreamBuf::new(descriptors, storage) {
                    Ok(buf) => {
                        self.st = SpkState::Filling(tx, buf);
                        self.partial = 0;
                        self.queued = false;
                        self.end = Instant::now();
                        Ok(())
                    }
                    Err(_) => {
                        self.dev.tx = Some(tx);
                        Err(AudioError::Driver)
                    }
                }
            }
            other => {
                self.st = other;
                Ok(())
            }
        }
    }

    /// Push stereo frames made from `pcm`; returns how many samples were taken. (Each frame
    /// is four byte stores: a `copy_from_slice` of four bytes is a call of `memcpy` in this
    /// crate's `z` build, 24 000 times a second while audio plays; docs/decisions/image-size.md.)
    fn push(&mut self, pcm: &[i16]) -> usize {
        let lim = &mut self.lim;
        #[cfg(feature = "bringup")]
        let rate = self.rate;
        let mut frames = |dst: &mut [u8]| {
            let m = (dst.len() / 4).min(pcm.len());
            for (f, &s) in dst[..m * 4].chunks_exact_mut(4).zip(pcm) {
                let [lo, hi] = lim.sample(s).to_le_bytes();
                (f[0], f[1], f[2], f[3]) = (lo, hi, lo, hi);
            }
            // (the trace's speaker recording: what goes to I2S)
            #[cfg(feature = "bringup")]
            crate::probe::trace::spk::feed(
                dst[..m * 4]
                    .chunks_exact(4)
                    .map(|f| i16::from_le_bytes([f[0], f[1]])),
                rate,
            );
            m
        };
        match &mut self.st {
            SpkState::Filling(_, buf) => {
                let mut taken = 0;
                buf.push_with(|dst| {
                    taken = frames(dst);
                    taken * 4
                });
                self.queued |= taken > 0;
                taken
            }
            SpkState::Running(t) => {
                let mut chunk = [0u8; 512];
                let room = t.available_bytes().min(chunk.len()) & !3;
                let m = frames(&mut chunk[..room]);
                t.push(&chunk[..m * 4]);
                m
            }
            SpkState::Broken => 0,
        }
    }
}

/// Bring-up: the timeline trace's record of one speaker write, made when it returns.
#[cfg(feature = "bringup")]
struct SpkTraced(u32, u32, u32);

#[cfg(feature = "bringup")]
impl Drop for SpkTraced {
    fn drop(&mut self) {
        if self.0 != 0 {
            let took = tracehook::since(self.0);
            tracehook::ev(tracehook::kind::SPK_DMA, 0, self.1, self.2, took);
        }
    }
}

impl SpeakerStream for SpeakerPlay<'_> {
    async fn write(&mut self, mut pcm: &[i16]) -> Result<(), AudioError> {
        self.held |= !pcm.is_empty();
        // everything queued has left the speaker a while ago: the transfer is at its end
        if matches!(self.st, SpkState::Running(_))
            && Instant::now() > self.end + Duration::from_millis(5)
        {
            let gap = (Instant::now() - self.end).as_millis() as u32;
            #[cfg(feature = "bringup")]
            tracehook::ev(tracehook::kind::SPK_DRY, 0, gap, 0, 0);
            self.dry += 1;
            self.dry_ms += gap;
            self.dry_max_ms = self.dry_max_ms.max(gap);
            self.rewind()?;
        }
        #[cfg(feature = "bringup")]
        let (t0, total, room0) = {
            let room = match &mut self.st {
                SpkState::Running(t) => t.available_bytes() as u32,
                _ => u32::MAX,
            };
            (tracehook::now(), pcm.len() as u32, room)
        };
        #[cfg(feature = "bringup")]
        let _traced = SpkTraced(t0, total, room0);
        while !pcm.is_empty() {
            let n = self.push(pcm);
            pcm = &pcm[n..];
            self.samples += n as u32;
            self.partial = (self.partial + n) % (SPK_CHUNK / 4);
            let now = Instant::now();
            self.end =
                self.end.max(now) + Duration::from_micros(n as u64 * 1_000_000 / self.rate as u64);
            if pcm.is_empty() {
                break;
            }
            match &mut self.st {
                // the ring is full: start playing
                SpkState::Filling(..) => self.start()?,
                SpkState::Running(t) => {
                    if n == 0 {
                        // room appears when a descriptor has been played: within
                        // milliseconds. No sign of life in 300 ms, or an error: start over
                        let room = embassy_time::with_timeout(
                            Duration::from_millis(300),
                            t.wait_for_available_async(),
                        )
                        .await;
                        if !matches!(room, Ok(Ok(()))) {
                            log::warn!("speaker: transfer stalled ({room:?}), restarting");
                            self.rewind()?;
                        }
                    }
                }
                SpkState::Broken => return Err(AudioError::Driver),
            }
        }
        Ok(())
    }

    async fn drain(&mut self) -> Result<(), AudioError> {
        // the limiter's delay line holds the last samples: silence pushes them out
        if self.held {
            let samples = self.samples;
            self.write(&[0; DELAY]).await?;
            (self.samples, self.held) = (samples, false);
        }
        // only whole descriptors are queued: pad the last one with silence
        if self.partial != 0 {
            let pad = [0i16; SPK_CHUNK / 4];
            let (end, samples) = (self.end, self.samples);
            let n = SPK_CHUNK / 4 - self.partial;
            self.write(&pad[..n]).await?;
            (self.end, self.samples) = (end, samples);
        }
        if matches!(self.st, SpkState::Filling(..)) && !self.queued {
            return Ok(());
        }
        self.start()?;
        Timer::at(self.end + Duration::from_millis(2)).await;
        Ok(())
    }
}

impl Drop for SpeakerPlay<'_> {
    fn drop(&mut self) {
        log::info!(
            "speaker: {} ms of sound in {} ms; ran dry {} times ({} ms, longest {} ms)",
            self.samples as u64 * 1000 / self.rate as u64,
            self.opened.elapsed().as_millis(),
            self.dry,
            self.dry_ms,
            self.dry_max_ms
        );
        match core::mem::replace(&mut self.st, SpkState::Broken) {
            SpkState::Filling(tx, buf) => {
                self.dev.tx = Some(tx);
                self.dev.buf = Some(buf);
            }
            SpkState::Running(t) => {
                let (tx, buf) = t.stop();
                self.dev.tx = Some(tx);
                self.dev.buf = Some(buf);
            }
            SpkState::Broken => {}
        }
    }
}
