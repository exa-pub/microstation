//! BOOT and PWR, the LED, and the battery latch.
//!
//! * **Keys.** BOOT = `Key::A`, PWR = `Key::B` (`epaper_1in54_v2_bsp::buttons`: 20 ms debounce, a
//!   key held since power-on is ignored until it is released). Every debounced edge goes to the
//!   UI stamped with the time of the edge, not the time it is delivered: a refresh in progress
//!   (0.6 s) cannot turn a click into a hold. The frontend recognises the presses.
//! * **LED** (green, GPIO3, low = lit): a short blink at every key-down (the glass answers
//!   0.6 s later) and for `Power::nudge` ([`blink`]).
//! * **Latch** (GPIO17, high = keep the battery connected; `main`'s first statement raised
//!   it). PWR held for [`POWER_OFF_MS`] drops it: on battery the board loses power when PWR is
//!   released (PWR itself holds the battery switch while it is down). On USB the latch does
//!   nothing (VSYS comes from VBUS): if the board still runs [`STILL_ON_MS`] after the release,
//!   the latch is raised again and nothing else happens. No "off" picture, no shutdown of the
//!   panel or the codec: the glass keeps the last picture. **Unverified on battery** (none is
//!   fitted on the bench boards): the schematic and the vendor's firmware say the latch is
//!   what keeps the board on.
use embassy_futures::select::{Either4, select4};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::{Instant, Timer};
use esp_hal::gpio::{Input, Output};
use epaper_1in54_v2_bsp::buttons::{self, ButtonConfig, Event};
use station::platform::{InputEvent, Key};

/// PWR held this long drops the battery latch (the bsp's default; well above the UI's long
/// press of 600 ms).
pub const POWER_OFF_MS: u32 = 3_000;
/// After the latch was dropped and PWR released: still running this much later means USB.
const STILL_ON_MS: u64 = 1_000;
/// The LED's blink at a key-down.
const KEY_BLINK_MS: u32 = 60;
/// ... and for `Power::nudge` (the wake word was heard).
pub const NUDGE_MS: u32 = 150;

/// A blink of the LED for this many milliseconds (any core).
static BLINK: Signal<CriticalSectionRawMutex, u32> = Signal::new();

/// Blink the LED for `ms` milliseconds.
pub fn blink(ms: u32) {
    BLINK.signal(ms);
}

pub struct Buttons {
    boot: Input<'static>,
    pwr: Input<'static>,
    led: Output<'static>,
    hold: Output<'static>,
}

impl Buttons {
    pub(super) fn new(
        boot: Input<'static>,
        pwr: Input<'static>,
        led: Output<'static>,
        hold: Output<'static>,
    ) -> Self {
        Self {
            boot,
            pwr,
            led,
            hold,
        }
    }

    /// Turn the key edges into input events (with the time of the edge), forever.
    pub async fn run(mut self, mut emit: impl AsyncFnMut(InputEvent, Instant)) -> ! {
        let mut state = buttons::Buttons::new(ButtonConfig {
            power_off_ms: POWER_OFF_MS,
            ..ButtonConfig::DEFAULT
        });
        let key = |k: buttons::Key| match k {
            buttons::Key::A => Key::A,
            buttons::Key::B => Key::B,
        };
        // the LED goes dark at this time; the latch is raised again at this time
        let mut led_off: Option<u64> = None;
        let mut relatch: Option<u64> = None;
        let mut latch_dropped = false;
        loop {
            let now = Instant::now().as_millis();
            for t in state.update(now, self.boot.is_low(), self.pwr.is_low()) {
                let at = Instant::from_millis(t.at_ms);
                match t.event {
                    Event::Down(k) => {
                        self.led.set_low();
                        led_off = Some(now + KEY_BLINK_MS as u64);
                        emit(InputEvent::Key { key: key(k), down: true }, at).await;
                    }
                    Event::Up(k) => {
                        emit(InputEvent::Key { key: key(k), down: false }, at).await;
                        if latch_dropped && k == state.key_of(buttons::Button::Pwr) {
                            relatch = Some(now + STILL_ON_MS);
                        }
                    }
                    Event::PowerOff => {
                        log::warn!(
                            "power: PWR held {POWER_OFF_MS} ms: battery latch dropped (on battery the board is off when PWR is released)"
                        );
                        self.hold.set_low();
                        latch_dropped = true;
                    }
                    Event::Short(_) | Event::Long(_) => {}
                }
            }
            if relatch.is_some_and(|t| now >= t) {
                relatch = None;
                latch_dropped = false;
                self.hold.set_high();
                log::info!("power: still running after PWR was released: on USB; latch held again");
            }
            if led_off.is_some_and(|t| now >= t) {
                led_off = None;
                self.led.set_high();
            }
            let deadline = [state.next_deadline(), led_off, relatch]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(now + 3_600_000);
            match select4(
                self.boot.wait_for_any_edge(),
                self.pwr.wait_for_any_edge(),
                Timer::at(Instant::from_millis(deadline)),
                BLINK.wait(),
            )
            .await
            {
                Either4::Fourth(ms) => {
                    self.led.set_low();
                    led_off = Some(Instant::now().as_millis() + ms as u64);
                }
                _ => {}
            }
        }
    }
}
