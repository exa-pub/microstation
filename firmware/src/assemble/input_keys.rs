//! One to three keys on SoC pins, a knob, the LED, and the battery latch.
//!
//! * **Keys** (`table::Keys`): each pin's pressed level from the descriptor (to ground with the
//!   SoC's pull-up, or driven high); each is `Keys::of`'s key (A, B, C; a knob's push is B).
//!   Keys on an IO expander's inputs (`board_keys = "gpio-expander"`) or on a resistor ladder
//!   (`gpio-ladder`: one ADC pad, a key held while the pad's voltage is in its window,
//!   `Polled::Ladder`) or of a keypad (`gpio-keypad`: a T-Keyboard on I2C in its raw mode, a
//!   bit per key held, `Polled::Keypad`) are read every [`POLL_MS`].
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

#[allow(unused_imports)]
use super::table::Polled;
use super::{
    desc::{self, board},
    lines::Switch,
};

/// The keys the UI reads, and those of them on SoC pins (a shared image: the most a board has;
/// a key a board has not is never pressed).
#[cfg(not(shared))]
const KEYS: usize = desc::BOARD.keys.count as usize;
#[cfg(not(shared))]
const SOC_KEYS: usize = desc::BOARD.keys.soc as usize;
#[cfg(shared)]
const KEYS: usize = 3;
#[cfg(shared)]
const SOC_KEYS: usize = 3;

/// The most keys read by polling.
#[allow(dead_code)]
const POLLED: usize = if cfg!(shared) { KEYS } else { KEYS - SOC_KEYS };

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
#[cfg(all(board_keys = "gpio-ladder", not(shared)))]
pub(super) struct Ladder {
    adc: esp_hal::analog::adc::Adc<'static, desc::AdcPeriph, esp_hal::Blocking>,
    pad: esp_hal::analog::adc::AdcPin<
        desc::LadderPin,
        desc::AdcPeriph,
        esp_hal::analog::adc::AdcCalCurve<desc::AdcPeriph>,
    >,
}

#[cfg(all(board_keys = "gpio-ladder", not(shared)))]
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

/// ... of the board's pad, whichever it is: the pin is part of esp-hal's types, so the reading
/// is a closure over it.
#[cfg(all(board_keys = "gpio-ladder", shared))]
pub(super) struct Ladder(alloc::boxed::Box<dyn FnMut() -> Option<u16>>);

#[cfg(all(board_keys = "gpio-ladder", shared))]
impl Ladder {
    pub(super) fn new(pad: u8) -> Option<Self> {
        use esp_hal::{
            analog::adc::{Adc, AdcCalCurve, AdcConfig, Attenuation},
            peripherals::{self, ADC1},
        };
        macro_rules! on {
            ($pad:expr, $n:literal, $gpio:ident) => {
                if $pad == $n {
                    // SAFETY: the board's ladder has the pad and the ADC to itself
                    let (adc, pin) = unsafe { (ADC1::steal(), peripherals::$gpio::steal()) };
                    let mut cfg = AdcConfig::new();
                    let mut pin = cfg
                        .enable_pin_with_cal::<_, AdcCalCurve<ADC1<'static>>>(pin, Attenuation::_11dB);
                    let mut adc = Adc::new(adc, cfg);
                    return Some(Self(alloc::boxed::Box::new(move || {
                        nb::block!(adc.read_oneshot(&mut pin)).ok()
                    })));
                }
            };
        }
        desc::ladder_pads!(on, pad);
        None
    }

    /// The pad's voltage, mV.
    fn read_mv(&mut self) -> Option<u16> {
        (self.0)()
    }
}

/// The keypad's columns, a bit per row held (`None`: it did not answer). Its raw mode (command
/// 03h) is asked for until it answers.
#[cfg(board_keys = "gpio-keypad")]
async fn keypad_read(addr: u8, raw: &mut bool) -> Option<[u8; 5]> {
    use embedded_hal_async::i2c::I2c;
    let mut bus = super::lines::bus_locked(0).await;
    let mut i2c = super::Locked(&mut bus);
    if !*raw {
        i2c.write(addr, &[0x03]).await.ok()?;
        *raw = true;
    }
    let mut cols = [0u8; 5];
    i2c.read(addr, &mut cols).await.ok()?;
    Some(cols)
}

/// A key's pin (a shared image: a board may have fewer).
#[cfg(not(shared))]
type KeyPin<'d> = Input<'d>;
#[cfg(shared)]
type KeyPin<'d> = Option<Input<'d>>;

/// The pin reads high.
#[inline(always)]
fn high(pin: &KeyPin<'_>, #[allow(unused)] pressed_high: bool) -> bool {
    #[cfg(not(shared))]
    return pin.is_high();
    // (a key that is not there: released)
    #[cfg(shared)]
    return pin.as_ref().map_or(!pressed_high, |p| p.is_high());
}

/// The pin's next edge.
#[cfg(not(shared))]
#[inline(always)]
fn edge<'a>(pin: &'a mut KeyPin<'_>) -> impl Future<Output = ()> + 'a {
    pin.wait_for_any_edge()
}
#[cfg(shared)]
async fn edge(pin: &mut KeyPin<'_>) {
    match pin {
        Some(p) => p.wait_for_any_edge().await,
        None => core::future::pending().await,
    }
}

/// The encoder's contacts (a shared image: of a board with a knob).
#[cfg(all(board_knob = "gpio", not(shared)))]
type Knob = [Input<'static>; 2];
#[cfg(all(board_knob = "gpio", shared))]
type Knob = Option<[Input<'static>; 2]>;

#[cfg(board_knob = "gpio")]
fn knob_input(p: AnyPin<'static>) -> Input<'static> {
    Input::new(p, InputConfig::default().with_pull(Pull::Up))
}

#[cfg(board_knob = "gpio")]
async fn knob_edge(knob: &mut Knob) {
    #[cfg(shared)]
    let Some(knob) = knob else {
        return core::future::pending().await;
    };
    let [a, b] = knob;
    select(a.wait_for_any_edge(), b.wait_for_any_edge()).await;
}

pub struct Keys {
    pins: [KeyPin<'static>; SOC_KEYS],
    #[cfg(all(board_keys = "gpio-ladder", not(shared)))]
    ladder: Ladder,
    #[cfg(all(board_keys = "gpio-ladder", shared))]
    ladder: Option<Ladder>,
    /// The encoder's contacts A and B.
    #[cfg(board_knob = "gpio")]
    knob: Knob,
    led: desc::LedLine,
    latch: desc::LatchLine,
}

/// The key on `pin`, `high` while pressed.
fn key_input(pin: AnyPin<'static>, high: bool) -> Input<'static> {
    // (a key to ground reads high through the pull-up while released)
    let pull = if high { Pull::None } else { Pull::Up };
    Input::new(pin, InputConfig::default().with_pull(pull))
}

impl Keys {
    #[cfg(not(shared))]
    pub(super) fn new(
        pins: [AnyPin<'static>; SOC_KEYS],
        #[cfg(board_knob = "gpio")] knob: [AnyPin<'static>; 2],
        #[cfg(board_keys = "gpio-ladder")] ladder: Ladder,
        led: desc::LedLine,
        latch: desc::LatchLine,
    ) -> Self {
        let mut i = 0;
        let pins = pins.map(|p| {
            i += 1;
            key_input(p, board().keys.high[i - 1])
        });
        Self {
            pins,
            #[cfg(board_keys = "gpio-ladder")]
            ladder,
            #[cfg(board_knob = "gpio")]
            knob: knob.map(knob_input),
            led,
            latch,
        }
    }

    /// The board's keys, from its description.
    #[cfg(shared)]
    pub(super) fn new(led: desc::LedLine, latch: desc::LatchLine) -> Self {
        let (keys, w) = (&board().keys, &board().wires);
        Self {
            pins: core::array::from_fn(|i| {
                desc::opt_pin(w.keys[i]).map(|p| key_input(p, keys.high[i]))
            }),
            #[cfg(board_keys = "gpio-ladder")]
            ladder: Ladder::new(w.ladder),
            #[cfg(board_knob = "gpio")]
            knob: match w.knob.map(desc::opt_pin) {
                [Some(a), Some(b)] => Some([knob_input(a), knob_input(b)]),
                _ => None,
            },
            led,
            latch,
        }
    }

    /// Turn the key edges and the knob's detents into input events (with the time of the
    /// edge), forever.
    pub async fn run(mut self, mut emit: impl AsyncFnMut(InputEvent, Instant)) -> ! {
        let mut state = buttons::Buttons::<KEYS, { 3 * KEYS }>::new(ButtonConfig {
            power_off_ms: board().keys.off_ms,
            power: board().keys.power,
            ..ButtonConfig::DEFAULT
        });
        #[cfg(all(board_knob = "gpio", not(shared)))]
        let mut knob = buttons::Encoder::new(self.knob[0].is_high(), self.knob[1].is_high());
        #[cfg(all(board_knob = "gpio", shared))]
        let mut knob = match &self.knob {
            Some([a, b]) => buttons::Encoder::new(a.is_high(), b.is_high()),
            None => buttons::Encoder::new(true, true),
        };
        // the LED goes dark at this time; the latch is raised again at this time
        let mut led_off: Option<u64> = None;
        let mut relatch: Option<u64> = None;
        let mut latch_dropped = false;
        // the polled keys: held or not, the next read
        #[cfg(any(
            board_keys = "gpio-expander",
            board_keys = "gpio-ladder",
            board_keys = "gpio-keypad"
        ))]
        let (mut held, mut poll) = ([false; POLLED], 0u64);
        #[cfg(board_keys = "gpio-keypad")]
        let mut raw = false;
        // the PMIC's power key: held until this time after a click, the next read
        #[cfg(board_pmic_key = "m5pm1")]
        let (mut click_until, mut pmic_poll) = (0u64, 0u64);
        loop {
            let now = Instant::now().as_millis();
            #[cfg(board_pmic_key = "m5pm1")]
            if board().keys.pmic.is_some() && now >= pmic_poll {
                let presses = {
                    let mut bus = super::lines::bus_locked(0).await;
                    m5pm1::M5pm1::new(super::Locked(&mut bus), board().pmic.addr)
                        .take_key_presses()
                        .await
                };
                match presses {
                    Ok(p) if p.double => {
                        log::warn!("power: the power key clicked twice: off");
                        let mut bus = super::lines::bus_locked(0).await;
                        let _ = m5pm1::M5pm1::new(super::Locked(&mut bus), board().pmic.addr)
                            .power_off()
                            .await;
                    }
                    Ok(p) if p.single => click_until = now + CLICK_MS,
                    _ => {}
                }
                pmic_poll = now + POLL_MS;
            }
            #[cfg(any(
                board_keys = "gpio-expander",
                board_keys = "gpio-ladder",
                board_keys = "gpio-keypad"
            ))]
            if now >= poll {
                #[allow(unused_variables)]
                let first = board().keys.soc as usize;
                match board().keys.polled {
                    #[cfg(any(board_keys = "gpio", board_keys = "none"))]
                    Polled::None => {}
                    #[cfg(board_keys = "gpio-expander")]
                    Polled::Expander(at) => {
                        for (k, (h, at)) in held.iter_mut().zip(at).enumerate() {
                            if let Some(l) = super::lines::input(*at).await {
                                *h = l == board().keys.high[first + k];
                            }
                        }
                    }
                    #[cfg(board_keys = "gpio-ladder")]
                    Polled::Ladder(windows) => {
                        #[cfg(not(shared))]
                        let mv = self.ladder.read_mv();
                        #[cfg(shared)]
                        let mv = self.ladder.as_mut().and_then(Ladder::read_mv);
                        if let Some(mv) = mv {
                            for (h, (lo, hi)) in held.iter_mut().zip(windows) {
                                *h = (*lo..*hi).contains(&mv);
                            }
                        }
                    }
                    #[cfg(board_keys = "gpio-keypad")]
                    Polled::Keypad(addr, cells) => {
                        if let Some(cols) = keypad_read(addr, &mut raw).await {
                            for (h, (row, col)) in held.iter_mut().zip(cells) {
                                *h = cols.get(*col as usize).is_some_and(|c| c >> *row & 1 != 0);
                            }
                        }
                    }
                }
                #[cfg(any(board_keys = "gpio", board_keys = "none"))]
                let more = !matches!(board().keys.polled, Polled::None);
                #[cfg(not(any(board_keys = "gpio", board_keys = "none")))]
                let more = true;
                poll = if more { now + POLL_MS } else { u64::MAX };
            }
            #[cfg(not(any(
                board_keys = "gpio-expander",
                board_keys = "gpio-ladder",
                board_keys = "gpio-keypad"
            )))]
            let pressed = core::array::from_fn(|i| {
                i < SOC_KEYS && high(&self.pins[i], board().keys.high[i]) == board().keys.high[i]
            });
            #[cfg(any(
                board_keys = "gpio-expander",
                board_keys = "gpio-ladder",
                board_keys = "gpio-keypad"
            ))]
            let pressed = core::array::from_fn(|i| {
                let soc = board().keys.soc as usize;
                if i < soc {
                    high(&self.pins[i], board().keys.high[i]) == board().keys.high[i]
                } else {
                    held.get(i - soc).copied().unwrap_or(false)
                }
            });
            #[cfg(board_pmic_key = "m5pm1")]
            let pressed = {
                let mut p: [bool; KEYS] = pressed;
                if let Some(k) = board().keys.pmic {
                    p[k as usize] = now < click_until;
                }
                p
            };
            for t in state.update(now, pressed) {
                let at = Instant::from_millis(t.at_ms);
                match t.event {
                    Event::Down(k) => {
                        self.led.set(true).await;
                        led_off = Some(now + KEY_BLINK_MS as u64);
                        let key = board().keys.of[k as usize];
                        emit(InputEvent::Key { key, down: true }, at).await;
                    }
                    Event::Up(k) => {
                        let key = board().keys.of[k as usize];
                        emit(InputEvent::Key { key, down: false }, at).await;
                        if latch_dropped && board().keys.power == Some(k as usize) {
                            relatch = Some(now + STILL_ON_MS);
                        }
                    }
                    Event::PowerOff => {
                        log::warn!(
                            "power: key held {} ms: battery latch dropped (on battery the board is off at the release)",
                            board().keys.off_ms
                        );
                        self.latch.set(false).await;
                        latch_dropped = true;
                    }
                    Event::Short(_) | Event::Long(_) => {}
                }
            }
            #[cfg(board_knob = "gpio")]
            {
                #[cfg(not(shared))]
                let step = knob.update(self.knob[0].is_high(), self.knob[1].is_high());
                #[cfg(shared)]
                let step = match &self.knob {
                    Some([a, b]) => knob.update(a.is_high(), b.is_high()),
                    None => 0,
                };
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
                .min(if board().keys.pmic.is_some() { pmic_poll } else { u64::MAX })
                .min(if click_until > now { click_until } else { u64::MAX });
            // a key's edge, the knob's, a deadline, a blink
            let edges = select_array(self.pins.each_mut().map(edge));
            #[cfg(board_knob = "gpio")]
            let edges = select(edges, knob_edge(&mut self.knob));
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
