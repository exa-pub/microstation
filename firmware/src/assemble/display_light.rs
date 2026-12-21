//! A headless board's status light as the station's `Display` (`ui-headless`): its LEDs are a
//! row of pixels, one each, in the framebuffer. Addressable LEDs (WS2812, SK6812) on an RMT
//! channel (`board_light = "ws2812"`), a plain LED on its line (`"line"`), or nothing.
//!
//! RMT: 80 MHz over 2, 40 MHz ticks; the frame in the channel's memory (up to four blocks,
//! borrowed from the channels after it: 192 codes, 7 LEDs). A longer frame (the Satellite1's 24
//! LEDs: 577 codes) is refilled half a memory at a time from the RMT's own interrupt: a half
//! goes out in 120 µs, which the task, beside the audio engine, does not reliably meet. (Four
//! blocks, not all eight: m5emu maps 256 of the S3's 384 words.) The line stays low for the
//! latch after each frame.
#[cfg(board_light = "ws2812")]
use esp_hal::ram;
use station::platform::{Display, Rect};

use super::{H, W};
use crate::fb::FrameBuf;

pub type Panel = Light;

/// (the Core2's count of SPI transfers whose completion was lost; none here)
pub static LCD_LOST: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// (the panel transfer counters; a light has none)
#[cfg(feature = "bringup")]
pub static LCD_XFERS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
#[cfg(feature = "bringup")]
pub static LCD_FB_BYTES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// The LEDs' level: the picture's colours at this much of 255 (an LED at full is glaring).
#[cfg(board_light = "ws2812")]
const LEVEL: u32 = 64;
/// The RMT's ticks.
#[cfg(board_light = "ws2812")]
const TICK_HZ: u32 = 40_000_000;
#[cfg(board_light = "ws2812")]
const ENCODER: ws2812::Encoder =
    ws2812::Encoder::new(super::desc::LIGHT_CHIP, ws2812::Order::Grb, TICK_HZ);
/// Pulse codes of a frame, and the channel memory blocks (48 codes each) that hold it or, for a
/// longer frame, its first part.
#[cfg(board_light = "ws2812")]
const CODES: usize = ENCODER.symbols(W);
#[cfg(board_light = "ws2812")]
const BLOCKS: u8 = if CODES.div_ceil(48) < 4 {
    CODES.div_ceil(48) as u8
} else {
    4
};

/// The channel between frames, or the frame on its way (the interrupt refills from it).
#[cfg(board_light = "ws2812")]
enum Tx {
    Idle(esp_hal::rmt::Channel<'static, esp_hal::Blocking, esp_hal::rmt::Tx>),
    Busy(esp_hal::rmt::TxTransaction<'static, 'static>),
}
#[cfg(board_light = "ws2812")]
static TX: critical_section::Mutex<core::cell::RefCell<Option<Tx>>> =
    critical_section::Mutex::new(core::cell::RefCell::new(None));
/// The frame is out (or failed: `true`).
#[cfg(board_light = "ws2812")]
static SENT: embassy_sync::signal::Signal<embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex, bool> =
    embassy_sync::signal::Signal::new();

pub struct Light {
    fb: FrameBuf,
    #[cfg(board_light = "ws2812")]
    codes: alloc::boxed::Box<[esp_hal::rmt::PulseCode; CODES]>,
    #[cfg(board_light = "line")]
    line: super::desc::LightLine,
}

/// The LEDs on their data pin.
#[cfg(board_light = "ws2812")]
pub(super) fn init(
    rmt: esp_hal::peripherals::RMT<'static>,
    pin: impl esp_hal::gpio::interconnect::PeripheralOutput<'static>,
) -> Light {
    use esp_hal::rmt::{Rmt, TxChannelConfig, TxChannelCreator};
    let mut rmt = Rmt::new(rmt, esp_hal::time::Rate::from_mhz(80)).unwrap();
    rmt.set_interrupt_handler(refill);
    let tx = rmt
        .channel0
        .configure_tx(
            &TxChannelConfig::default()
                .with_clk_divider(2)
                .with_idle_output(true)
                .with_idle_output_level(esp_hal::gpio::Level::Low)
                .with_memsize(BLOCKS),
        )
        .unwrap()
        .with_pin(pin);
    critical_section::with(|cs| TX.borrow_ref_mut(cs).replace(Tx::Idle(tx)));
    Light {
        fb: FrameBuf::new(W, H),
        codes: alloc::boxed::Box::new([esp_hal::rmt::PulseCode::end_marker(); CODES]),
    }
}

/// The plain LED on its line.
#[cfg(board_light = "line")]
pub(super) fn init(line: super::desc::LightLine) -> Light {
    Light {
        fb: FrameBuf::new(W, H),
        line,
    }
}

/// No light: the frame goes nowhere.
#[cfg(not(any(board_light = "ws2812", board_light = "line")))]
pub(super) fn init() -> Light {
    Light {
        fb: FrameBuf::new(W, H),
    }
}

impl Light {
    /// (The ESP32's framebuffer moves to the APP core's PSRAM half; nothing to move here.)
    pub fn renew_frame(&mut self) {}

    /// Starts the frame in `codes`; whether it started (then `SENT` follows).
    #[cfg(board_light = "ws2812")]
    fn send(&mut self) -> bool {
        // SAFETY: `codes` is not written again before `SENT`: `flush` waits for it
        let codes: &'static [esp_hal::rmt::PulseCode] =
            unsafe { core::slice::from_raw_parts(self.codes.as_ptr(), CODES) };
        critical_section::with(|cs| {
            let mut tx = TX.borrow_ref_mut(cs);
            let Some(Tx::Idle(ch)) = tx.take() else {
                return false;
            };
            match ch.transmit(codes) {
                Ok(t) => {
                    tx.replace(Tx::Busy(t));
                    listen(true);
                    true
                }
                Err((e, ch)) => {
                    log::warn!("light: {e:?}");
                    tx.replace(Tx::Idle(ch));
                    false
                }
            }
        })
    }
}

/// Channel 0's threshold (half the memory sent), end and error interrupts.
#[cfg(board_light = "ws2812")]
#[ram]
fn listen(on: bool) {
    esp_hal::peripherals::RMT::regs().int_ena().modify(|_, w| {
        w.ch_tx_thr_event(0).bit(on);
        w.ch_tx_end(0).bit(on);
        w.ch_tx_err(0).bit(on)
    });
}

/// The frame's next half into the half of the memory just sent; at its end the channel back.
#[cfg(board_light = "ws2812")]
#[esp_hal::handler(priority = esp_hal::interrupt::Priority::Priority3)]
#[ram]
fn refill() {
    critical_section::with(|cs| {
        let mut tx = TX.borrow_ref_mut(cs);
        let Some(Tx::Busy(t)) = tx.as_mut() else {
            listen(false);
            return;
        };
        if !t.poll() {
            return;
        }
        listen(false);
        let Some(Tx::Busy(t)) = tx.take() else {
            return;
        };
        let (ch, failed) = match t.wait() {
            Ok(ch) => (ch, false),
            Err((_, ch)) => (ch, true),
        };
        tx.replace(Tx::Idle(ch));
        SENT.signal(failed);
    });
}

impl Display for Light {
    type Frame = FrameBuf;

    fn frame(&mut self) -> &mut FrameBuf {
        &mut self.fb
    }

    #[allow(unused_variables)]
    async fn flush(&mut self, dirty: &[Rect]) {
        if dirty.is_empty() {
            return;
        }
        #[cfg(board_light = "ws2812")]
        {
            let mut leds = [ws2812::Color::OFF; W];
            for (x, led) in leds.iter_mut().enumerate() {
                let p = self.fb.pixel(x, 0);
                let ch = |v: u16, bits: u32| (v as u32 * 255 / ((1 << bits) - 1)) * LEVEL / 255;
                *led = ws2812::Color::rgb(
                    ch(p >> 11, 5) as u8,
                    ch((p >> 5) & 0x3F, 6) as u8,
                    ch(p & 0x1F, 5) as u8,
                );
            }
            if ENCODER.encode(&leds, &mut self.codes[..]).is_some() && self.send() {
                if SENT.wait().await {
                    log::warn!("light: the frame failed");
                }
                embassy_time::Timer::after_micros(ws2812::RESET_US as u64).await;
            }
        }
        #[cfg(board_light = "line")]
        {
            use super::lines::Switch;
            self.line.set(self.fb.pixel(0, 0) != 0).await;
        }
    }
}

/// From the panic handler: nothing (the light keeps what it showed).
pub fn crash_screen(_title: &str, _text: &str) {}
