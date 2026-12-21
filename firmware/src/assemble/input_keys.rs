//! One to three keys on SoC pins, a knob, the LED, and the battery latch.
//!
//! * **Keys** (`desc::KEYS`): each pin's pressed level from the descriptor (to ground with the
//!   SoC's pull-up, or driven high); each is `KEY_OF`'s key (A, B, C; a knob's push is B).
//!   Keys on an IO expander's inputs (`board_keys = "gpio-expander"`) or on a resistor ladder
//!   (`gpio-ladder`: one ADC pad, a key held while the pad's voltage is in its window,
//!   `desc::LADDER_KEYS`) or of a keypad (`gpio-keypad`: a T-Keyboard on I2C in its raw mode, a
//!   bit per key held, `desc::KEYPAD_CELLS`) are read every [`POLL_MS`].
//!   The PMIC's power key (`board_pmic_key`: an M5PM1's) reports clicks, read every
//!   [`POLL_MS`]: a click is a press of its key ([`CLICK_MS`] long); a double click switches
//!   the board off (on USB the PMIC keeps it running).
//!   `buttons`: 20 ms debounce, a key held since power-on is ignored until it is released.
//!   Every debounced edge goes to the UI stamped with the time of the edge, not the time it is
//!   delivered: a refresh in progress (0.6 s on e-paper) cannot turn a click into a hold. The
//!   frontend recognises the presses.
//! * **Knob** (`board_knob`): the encoder's two contacts by their edges; each detent is a click
//!   of C (clockwise) or A (anticlockwise), as `KeyClass::Knob` says.
//! * **LED** (a line named `led`): a short blink at every key-down (the glass answers 0.6 s
//!   later on e-paper) and for `Power::nudge` ([`blink`]).
//! * **Latch** (`[station.power] latch`: keeps the battery connected; the power-up raised it).
//!   The power key (`off_key`) held for `POWER_OFF_MS` drops it: on battery the board loses
//!   power when the key is released (on the Waveshare e-paper PWR itself holds the battery
//!   switch while it is down). On USB the latch does nothing (VSYS comes from VBUS): if the
//!   board still runs [`STILL_ON_MS`] after the release, the latch is raised again and nothing
//!   else happens. No "off" picture, no shutdown of the panel or the codec: the glass keeps the
//!   last picture. **Unverified on battery** (none is fitted on the bench boards): the
//!   schematic and the vendor's firmware say the latch is what keeps the board on.
use buttons::{self, ButtonConfig, Event};
#[cfg(board_knob = "gpio")]
use embassy_futures::select::select;
use embassy_futures::select::{Either3, select_array, select3};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::{Instant, Timer};
use esp_hal::gpio::{AnyPin, Input, InputConfig, Pull};
use station::platform::InputEvent;
#[cfg(board_knob = "gpio")]
use station::platform::Key;

use super::{
    desc::{self, KEY_HIGH, KEY_OF, KEY_POWER, KEYS, POWER_OFF_MS, SOC_KEYS},
    lines::Switch,
};

/// How often the keys on an expander, a ladder or the PMIC are read.
#[cfg(any(
    board_keys = "gpio-expander",
    board_keys = "gpio-ladder",
    board_keys = "gpio-keypad",
    board_pmic_key = "m5pm1"
))]
const POLL_MS: u64 = 20;
/// A click of the PMIC's power key as a press this long (past the debounce).
#[cfg(board_pmic_key = "m5pm1")]
const CLICK_MS: u64 = 60;

#[allow(dead_code)] // (with both: `input_both`)
pub type InputDev = Keys;
/// After the latch was dropped and the power key released: still running this much later
/// means USB.
const STILL_ON_MS: u64 = 1_000;
/// The LED's blink at a key-down.
const KEY_BLINK_MS: u32 = 60;
/// ... and for `Power::nudge` (the wake word was heard).
#[allow(dead_code)] // (boards with a battery ADC: `power_adc`)
pub const NUDGE_MS: u32 = 150;

/// A blink of the LED for this many milliseconds (any core).
static BLINK: Signal<CriticalSectionRawMutex, u32> = Signal::new();

/// Blink the LED for `ms` milliseconds.
#[allow(dead_code)] // (boards with a battery ADC: `power_adc`)
pub fn blink(ms: u32) {
    BLINK.signal(ms);
}

/// The resistor ladder's pad on the ADC, at 11 dB, calibrated to millivolts.
#[cfg(board_keys = "gpio-ladder")]
pub(super) struct Ladder {
    adc: esp_hal::analog::adc::Adc<'static, desc::AdcPeriph, esp_hal::Blocking>,
    pad: esp_hal::analog::adc::AdcPin<
        desc::LadderPin,
        desc::AdcPeriph,
        esp_hal::analog::adc::AdcCalCurve<desc::AdcPeriph>,
    >,
}

#[cfg(board_keys = "gpio-ladder")]
impl Ladder {
    pub(super) fn new(adc: desc::AdcPeriph, pin: desc::LadderPin) -> Self {
        use esp_hal::analog::adc::{Adc, AdcCalCurve, AdcConfig, Attenuation};
        let mut cfg = AdcConfig::new();
        let pad = cfg.enable_pin_with_cal::<_, AdcCalCurve<desc::AdcPeriph>>(pin, Attenuation::_11dB);
        Self {
            adc: Adc::new(adc, cfg),
            pad,
        }
    }

    /// The pad's voltage, mV.
    fn read_mv(&mut self) -> Option<u16> {
        nb::block!(self.adc.read_oneshot(&mut self.pad)).ok()
    }
}

/// The keypad's columns, a bit per row held (`None`: it did not answer). Its raw mode (command
/// 03h) is asked for until it answers.
#[cfg(board_keys = "gpio-keypad")]
async fn keypad_read(raw: &mut bool) -> Option<[u8; 5]> {
    use embedded_hal_async::i2c::I2c;
    let mut bus = super::lines::bus_locked(0).await;
    let mut i2c = super::Locked(&mut bus);
    if !*raw {
        i2c.write(desc::KEYPAD_ADDR, &[0x03]).await.ok()?;
        *raw = true;
    }
    let mut cols = [0u8; 5];
    i2c.read(desc::KEYPAD_ADDR, &mut cols).await.ok()?;
    Some(cols)
}

pub struct Keys {
    pins: [Input<'static>; SOC_KEYS],
    #[cfg(board_keys = "gpio-ladder")]
    ladder: Ladder,
    /// The encoder's contacts A and B.
    #[cfg(board_knob = "gpio")]
    knob: [Input<'static>; 2],
    led: desc::LedLine,
    latch: desc::LatchLine,
}

impl Keys {
    pub(super) fn new(
        pins: [AnyPin<'static>; SOC_KEYS],
        #[cfg(board_knob = "gpio")] knob: [AnyPin<'static>; 2],
        #[cfg(board_keys = "gpio-ladder")] ladder: Ladder,
        led: desc::LedLine,
        latch: desc::LatchLine,
    ) -> Self {
        let mut i = 0;
        let pins = pins.map(|p| {
            // (a key to ground reads high through the pull-up while released)
            let pull = if KEY_HIGH[i] { Pull::None } else { Pull::Up };
            i += 1;
            Input::new(p, InputConfig::default().with_pull(pull))
        });
        Self {
            pins,
            #[cfg(board_keys = "gpio-ladder")]
            ladder,
            #[cfg(board_knob = "gpio")]
            knob: knob.map(|p| Input::new(p, InputConfig::default().with_pull(Pull::Up))),
            led,
            latch,
        }
    }

    /// Turn the key edges and the knob's detents into input events (with the time of the
    /// edge), forever.
    pub async fn run(mut self, mut emit: impl AsyncFnMut(InputEvent, Instant)) -> ! {
        let mut state = buttons::Buttons::<KEYS, { 3 * KEYS }>::new(ButtonConfig {
            power_off_ms: POWER_OFF_MS,
            power: KEY_POWER,
            ..ButtonConfig::DEFAULT
        });
        #[cfg(board_knob = "gpio")]
        let mut knob = buttons::Encoder::new(self.knob[0].is_high(), self.knob[1].is_high());
        // the LED goes dark at this time; the latch is raised again at this time
        let mut led_off: Option<u64> = None;
        let mut relatch: Option<u64> = None;
        let mut latch_dropped = false;
        // the expander's keys: their last levels (released: high), the next read
        #[cfg(board_keys = "gpio-expander")]
        let (mut exp, mut poll) = ([true; KEYS - SOC_KEYS], 0u64);
        // the ladder's or the keypad's keys: held or not, the next read
        #[cfg(any(board_keys = "gpio-ladder", board_keys = "gpio-keypad"))]
        let (mut held, mut poll) = ([false; KEYS - SOC_KEYS], 0u64);
        #[cfg(board_keys = "gpio-keypad")]
        let mut raw = false;
        // the PMIC's power key: held until this time after a click, the next read
        #[cfg(board_pmic_key = "m5pm1")]
        let (mut click_until, mut pmic_poll) = (0u64, 0u64);
        loop {
            let now = Instant::now().as_millis();
            #[cfg(board_pmic_key = "m5pm1")]
            if now >= pmic_poll {
                let presses = {
                    let mut bus = super::lines::bus_locked(0).await;
                    m5pm1::M5pm1::new(super::Locked(&mut bus), desc::PMIC_ADDR)
                        .take_key_presses()
                        .await
                };
                match presses {
                    Ok(p) if p.double => {
                        log::warn!("power: the power key clicked twice: off");
                        let mut bus = super::lines::bus_locked(0).await;
                        let _ = m5pm1::M5pm1::new(super::Locked(&mut bus), desc::PMIC_ADDR)
                            .power_off()
                            .await;
                    }
                    Ok(p) if p.single => click_until = now + CLICK_MS,
                    _ => {}
                }
                pmic_poll = now + POLL_MS;
            }
            #[cfg(board_keys = "gpio-expander")]
            if now >= poll {
                for (level, at) in exp.iter_mut().zip(desc::EXP_KEYS) {
                    if let Some(l) = super::lines::input(at).await {
                        *level = l;
                    }
                }
                poll = now + POLL_MS;
            }
            #[cfg(board_keys = "gpio-ladder")]
            if now >= poll {
                if let Some(mv) = self.ladder.read_mv() {
                    for (h, (lo, hi)) in held.iter_mut().zip(desc::LADDER_KEYS) {
                        *h = (lo..hi).contains(&mv);
                    }
                }
                poll = now + POLL_MS;
            }
            #[cfg(board_keys = "gpio-keypad")]
            if now >= poll {
                if let Some(cols) = keypad_read(&mut raw).await {
                    for (h, (row, col)) in held.iter_mut().zip(desc::KEYPAD_CELLS) {
                        *h = cols.get(col as usize).is_some_and(|c| c >> row & 1 != 0);
                    }
                }
                poll = now + POLL_MS;
            }
            #[cfg(board_keys = "gpio")]
            let pressed = core::array::from_fn(|i| {
                i < SOC_KEYS && self.pins[i].is_high() == KEY_HIGH[i]
            });
            #[cfg(any(board_keys = "gpio-ladder", board_keys = "gpio-keypad"))]
            let pressed = core::array::from_fn(|i| {
                if i < SOC_KEYS {
                    self.pins[i].is_high() == KEY_HIGH[i]
                } else {
                    held[i - SOC_KEYS]
                }
            });
            #[cfg(board_keys = "gpio-expander")]
            let pressed = core::array::from_fn(|i| {
                let high = if i < SOC_KEYS {
                    self.pins[i].is_high()
                } else {
                    exp[i - SOC_KEYS]
                };
                high == KEY_HIGH[i]
            });
            #[cfg(board_pmic_key = "m5pm1")]
            let pressed = {
                let mut p: [bool; KEYS] = pressed;
                if let Some(k) = desc::PMIC_KEY {
                    p[k] = now < click_until;
                }
                p
            };
            for t in state.update(now, pressed) {
                let at = Instant::from_millis(t.at_ms);
                match t.event {
                    Event::Down(k) => {
                        self.led.set(true).await;
                        led_off = Some(now + KEY_BLINK_MS as u64);
                        let key = KEY_OF[k as usize];
                        emit(InputEvent::Key { key, down: true }, at).await;
                    }
                    Event::Up(k) => {
                        let key = KEY_OF[k as usize];
                        emit(InputEvent::Key { key, down: false }, at).await;
                        if latch_dropped && KEY_POWER == Some(k as usize) {
                            relatch = Some(now + STILL_ON_MS);
                        }
                    }
                    Event::PowerOff => {
                        log::warn!(
                            "power: key held {POWER_OFF_MS} ms: battery latch dropped (on battery the board is off at the release)"
                        );
                        self.latch.set(false).await;
                        latch_dropped = true;
                    }
                    Event::Short(_) | Event::Long(_) => {}
                }
            }
            #[cfg(board_knob = "gpio")]
            {
                let step = knob.update(self.knob[0].is_high(), self.knob[1].is_high());
                if step != 0 {
                    let key = if step > 0 { Key::C } else { Key::A };
                    let at = Instant::now();
                    emit(InputEvent::Key { key, down: true }, at).await;
                    emit(InputEvent::Key { key, down: false }, at).await;
                }
            }
            if relatch.is_some_and(|t| now >= t) {
                relatch = None;
                latch_dropped = false;
                self.latch.set(true).await;
                log::info!("power: still running after the release: on USB; latch held again");
            }
            if led_off.is_some_and(|t| now >= t) {
                led_off = None;
                self.led.set(false).await;
            }
            let deadline = [state.next_deadline(), led_off, relatch]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(now + 3_600_000);
            #[cfg(any(
                board_keys = "gpio-expander",
                board_keys = "gpio-ladder",
                board_keys = "gpio-keypad"
            ))]
            let deadline = deadline.min(poll);
            #[cfg(board_pmic_key = "m5pm1")]
            let deadline = deadline
                .min(pmic_poll)
                .min(if click_until > now { click_until } else { u64::MAX });
            // a key's edge, the knob's, a deadline, a blink
            let edges = select_array(self.pins.each_mut().map(|p| p.wait_for_any_edge()));
            #[cfg(board_knob = "gpio")]
            let [a, b] = &mut self.knob;
            #[cfg(board_knob = "gpio")]
            let edges = select(edges, select(a.wait_for_any_edge(), b.wait_for_any_edge()));
            match select3(
                edges,
                Timer::at(Instant::from_millis(deadline)),
                BLINK.wait(),
            )
            .await
            {
                Either3::Third(ms) => {
                    self.led.set(true).await;
                    led_off = Some(Instant::now().as_millis() + ms as u64);
                }
                _ => {}
            }
        }
    }
}
