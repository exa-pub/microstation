//! A touch panel: the FocalTech family (FT6336U), Hynitron CST816/CST820 and CST9217/CST9220,
//! Goodix GT911/GT1151, Parade TT21100, or the touch side of an SPD2010, AXS15231B or ST77922
//! (`board_touch`), on the board's I2C bus or one of its own (`board_touch_bus`). Points go through the board's transform
//! (`desc::TOUCH`); a panel taller than the screen has keys in the strip below it.
use embassy_time::{Duration, Instant, Timer};
#[cfg(board_touch_int = "gpio")]
use esp_hal::gpio::Flex;
use station::platform::{InputEvent, Key, TouchPhase};

use super::{
    H, I2cBus, Locked, W,
    desc::{self, TOUCH_ADDR, TOUCH_H},
};

#[allow(dead_code)] // (with both: `input_both`)
pub type InputDev = Touch;

pub struct Touch {
    bus: &'static I2cBus,
    #[cfg(board_touch_int = "gpio")]
    int: Flex<'static>,
    /// (it remembers whether its firmware takes the reports' acknowledgement)
    #[cfg(board_touch = "cst92xx")]
    cst: cst92xx::Cst92xx<super::I2cDev>,
}

/// A GT911's INT at the level that picks its address, before the power-up's reset ends.
#[cfg(all(board_touch = "gt911", board_touch_int = "gpio"))]
pub(super) fn strap(
    pin: impl esp_hal::gpio::OutputPin + esp_hal::gpio::InputPin + 'static,
) -> Flex<'static> {
    let mut int = Flex::new(pin);
    int.set_level(desc::TOUCH_STRAP_HIGH.into());
    int.set_output_enable(true);
    int
}

impl Touch {
    /// The controller on the bus, after the power-up's reset; its interrupt (active low).
    #[cfg(board_touch_int = "gpio")]
    #[allow(unused_mut)] // (a GT911's INT is set up in `start`)
    pub(super) fn new(bus: &'static I2cBus, mut int: Flex<'static>) -> Self {
        // (a GT911's INT stays an output, low, until `run` starts)
        #[cfg(not(board_touch = "gt911"))]
        {
            int.set_output_enable(false);
            int.apply_input_config(&esp_hal::gpio::InputConfig::default());
            int.set_input_enable(true);
        }
        Self {
            bus,
            int,
            #[cfg(board_touch = "cst92xx")]
            cst: cst92xx::Cst92xx::new(super::I2cDev(bus), TOUCH_ADDR),
        }
    }

    /// The controller on the bus, read every 20 ms (no interrupt line).
    #[cfg(not(board_touch_int = "gpio"))]
    pub(super) fn new(bus: &'static I2cBus) -> Self {
        Self {
            bus,
            #[cfg(board_touch = "cst92xx")]
            cst: cst92xx::Cst92xx::new(super::I2cDev(bus), TOUCH_ADDR),
        }
    }

    /// Before the first report: a GT911's INT low for 50 ms after its reset (linux
    /// `goodix_reset`), then an input; log what answers at the address.
    async fn start(&mut self) {
        #[cfg(all(board_touch = "gt911", board_touch_int = "gpio"))]
        {
            self.int.set_low();
            Timer::after(Duration::from_millis(50)).await;
            self.int.set_output_enable(false);
            self.int
                .apply_input_config(&esp_hal::gpio::InputConfig::default());
            self.int.set_input_enable(true);
        }
        #[cfg(board_touch = "gt911")]
        {
            let mut bus = self.bus.lock().await;
            match gt911::Gt911::new(Locked(&mut bus), TOUCH_ADDR, desc::TOUCH_VARIANT)
                .probe()
                .await
            {
                Ok(i) => log::info!(
                    "touch: GT911 {:?} at {TOUCH_ADDR:#04x}, {} x {}",
                    core::str::from_utf8(&i.product_id).unwrap_or("?"),
                    i.x_max,
                    i.y_max
                ),
                Err(e) => log::warn!("touch: no GT911 at {TOUCH_ADDR:#04x}: {e:?}"),
            }
        }
        #[cfg(board_touch = "cst816")]
        {
            let mut bus = self.bus.lock().await;
            match cst816::Cst816::new(Locked(&mut bus), TOUCH_ADDR)
                .probe()
                .await
            {
                Ok(i) => log::info!("touch: {:?} at {TOUCH_ADDR:#04x}", i.variant),
                // (asleep after its reset: it answers to a touch)
                Err(e) => log::info!("touch: CST816 at {TOUCH_ADDR:#04x} not answering yet: {e:?}"),
            }
        }
        #[cfg(board_touch = "tt21100")]
        {
            let mut bus = self.bus.lock().await;
            if let Err(e) = tt21100::Tt21100::new(Locked(&mut bus), TOUCH_ADDR)
                .probe()
                .await
            {
                log::warn!("touch: no TT21100 at {TOUCH_ADDR:#04x}: {e:?}");
            }
        }
        // (debug-info mode, where current firmware reports; the legacy one back to normal)
        #[cfg(board_touch = "cst92xx")]
        match self.cst.probe(&mut embassy_time::Delay).await {
            Ok(i) => log::info!(
                "touch: {:?} project {:#06x} at {TOUCH_ADDR:#04x}, {} x {}",
                i.variant,
                i.project,
                i.resolution.0,
                i.resolution.1
            ),
            Err(e) => log::warn!("touch: no CST92xx at {TOUCH_ADDR:#04x}: {e:?}"),
        }
        #[cfg(board_touch = "cst3530")]
        {
            let mut bus = self.bus.lock().await;
            if let Err(e) = cst3530::Cst3530::new(Locked(&mut bus), TOUCH_ADDR)
                .start()
                .await
            {
                log::warn!("touch: no CST3530 at {TOUCH_ADDR:#04x}: {e:?}");
            }
        }
        #[cfg(board_touch = "st77922")]
        {
            let mut bus = self.bus.lock().await;
            if let Err(e) = st77922::St77922::new(Locked(&mut bus), TOUCH_ADDR)
                .probe()
                .await
            {
                log::warn!("touch: no ST77922 touch at {TOUCH_ADDR:#04x}: {e:?}");
            }
        }
    }

    /// The number of touches and the first point, in the screen's coordinates; `None` when the
    /// chip has nothing new or does not answer.
    async fn read(&mut self) -> Option<(u8, u16, u16)> {
        let (n, x, y) = {
            let mut bus = self.bus.lock().await;
            #[allow(unused_variables)]
            let i2c = Locked(&mut bus);
            #[cfg(board_touch = "ft6336u")]
            let r = {
                let t = ft6336u::Ft6336u::new(i2c, TOUCH_ADDR).read().await.ok()?;
                (t.count, t.x, t.y)
            };
            #[cfg(board_touch = "cst816")]
            let r = match cst816::Cst816::new(i2c, TOUCH_ADDR).read().await {
                Ok(Some(rep)) => first(&rep.touches),
                // in standby it does not answer: nobody touches it
                Ok(None) => (0, 0, 0),
                Err(_) => return None,
            };
            #[cfg(board_touch = "gt911")]
            let r = first(
                &gt911::Gt911::new(i2c, TOUCH_ADDR, desc::TOUCH_VARIANT)
                    .read::<1>()
                    .await
                    .ok()??,
            );
            #[cfg(board_touch = "tt21100")]
            let r = first(
                &tt21100::Tt21100::new(i2c, TOUCH_ADDR)
                    .read::<1>()
                    .await
                    .ok()??,
            );
            // (a read is also a step of its start-up walk: nothing new until a point packet)
            #[cfg(board_touch = "spd2010")]
            let r = first(
                &spd2010::Spd2010::new(i2c, TOUCH_ADDR)
                    .read(&mut embassy_time::Delay)
                    .await
                    .ok()??,
            );
            #[cfg(board_touch = "axs15231b")]
            let r = first(
                &axs15231b::Axs15231b::new(i2c, TOUCH_ADDR)
                    .read()
                    .await
                    .ok()?,
            );
            // (one point is enough: the first record)
            #[cfg(board_touch = "st77922")]
            let r = first(&st77922::St77922::new(i2c, TOUCH_ADDR).read().await.ok()?);
            // (nothing new, or a frame with a bad checksum: keep the last)
            #[cfg(board_touch = "cst3530")]
            let r = first(&cst3530::Cst3530::new(i2c, TOUCH_ADDR).read().await.ok()??);
            #[cfg(board_touch = "cst92xx")]
            let r = {
                drop(bus);
                // (no new snapshot: an echoed acknowledgement)
                first(&self.cst.read().await.ok()??)
            };
            r
        };
        if desc::TOUCH_MAPPED && n > 0 {
            let (x, y) = desc::TOUCH.apply(x, y);
            return Some((n, x, y));
        }
        Some((n, x, y))
    }

    /// Wait until the chip may have something: its interrupt low, or the next poll.
    async fn wait(&mut self) {
        #[cfg(board_touch_int = "gpio")]
        self.int.wait_for_low().await;
        #[cfg(not(board_touch_int = "gpio"))]
        Timer::after(Duration::from_millis(20)).await;
    }

    /// The interrupt line says nothing is pending (or there is none to ask).
    fn idle(&self) -> bool {
        #[cfg(board_touch_int = "gpio")]
        return self.int.is_high();
        #[cfg(not(board_touch_int = "gpio"))]
        true
    }

    /// Turn the controller's reports into input events, forever.
    ///
    /// INT goes low when there is a report (a level while a finger is down on the FT6336U,
    /// pulses on the others). So: wait for low without polling, then read reports every 10 ms
    /// until the touch count is 0. A touch that starts on the screen is a touch (clamped to the
    /// screen if it slides off); one that starts in the strip below is key A, B or C by thirds.
    /// Events are stamped with the time they are read (`emit`'s second argument).
    pub async fn run(mut self, mut emit: impl AsyncFnMut(InputEvent, Instant)) -> ! {
        #[derive(Clone, Copy, PartialEq)]
        enum Held {
            None,
            Screen(i16, i16),
            Key(Key),
        }
        let mut held = Held::None;
        self.start().await;
        loop {
            self.wait().await;
            loop {
                let report = self.read().await;
                match (report, held) {
                    (Some((n, x, y)), Held::None) if n > 0 && x < W as u16 && y < TOUCH_H => {
                        // (tests/boards.py: the panel's axes are the screen's)
                        #[cfg(feature = "bringup")]
                        log::info!("touch: down at {x} {y}");
                        if y < H as u16 {
                            held = Held::Screen(x as i16, y as i16);
                            emit(
                                InputEvent::Touch {
                                    phase: TouchPhase::Down,
                                    x: x as i16,
                                    y: y as i16,
                                },
                                Instant::now(),
                            )
                            .await;
                        } else {
                            let third = (W as u16 + 1) / 3;
                            let key = match x {
                                x if x < third => Key::A,
                                x if x < 2 * third => Key::B,
                                _ => Key::C,
                            };
                            held = Held::Key(key);
                            emit(InputEvent::Key { key, down: true }, Instant::now()).await;
                        }
                    }
                    (Some((n, x, y)), Held::Screen(px, py)) if n > 0 => {
                        let (x, y) = ((x as i16).min(W as i16 - 1), (y as i16).min(H as i16 - 1));
                        if (x, y) != (px, py) {
                            held = Held::Screen(x, y);
                            emit(
                                InputEvent::Touch {
                                    phase: TouchPhase::Move,
                                    x,
                                    y,
                                },
                                Instant::now(),
                            )
                            .await;
                        }
                    }
                    (Some((0, _, _)), Held::Screen(x, y)) => {
                        held = Held::None;
                        emit(
                            InputEvent::Touch {
                                phase: TouchPhase::Up,
                                x,
                                y,
                            },
                            Instant::now(),
                        )
                        .await;
                    }
                    (Some((0, _, _)), Held::Key(key)) => {
                        held = Held::None;
                        emit(InputEvent::Key { key, down: false }, Instant::now()).await;
                    }
                    _ => {}
                }
                if matches!(report, Some((0, _, _))) || (report.is_none() && self.idle()) {
                    break;
                }
                Timer::after(Duration::from_millis(10)).await;
            }
        }
    }
}

/// The count and the first point of a report.
#[allow(dead_code)]
fn first<const N: usize>(t: &touchpoints::Touches<N>) -> (u8, u16, u16) {
    match t.first() {
        Some(p) => (t.points().len() as u8, p.x, p.y),
        None => (0, 0, 0),
    }
}
