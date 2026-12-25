//! A touch panel: the FocalTech family (FT6336U), Hynitron CST816/CST820 and CST9217/CST9220,
//! Goodix GT911/GT1151, Parade TT21100, or the touch side of an SPD2010, AXS15231B or ST77922
//! (`table::TouchChip`), on the board's I2C bus or one of its own. Points go through the board's
//! transform (`TouchPanel::map`); a panel taller than the screen has keys in the strip below it.
use embassy_time::{Duration, Instant, Timer};
#[cfg(any(board_touch_int = "gpio", shared))]
use esp_hal::gpio::Flex;
use station::platform::{InputEvent, Key, TouchPhase};

#[allow(unused_imports)]
use super::{
    I2cBus, Locked, desc,
    desc::board,
    h, table,
    table::{TouchChip, TouchPanel},
    w,
};

#[allow(dead_code)] // (with both: `input_both`)
pub type InputDev = Touch;

/// The board's touch panel.
#[inline(always)]
fn panel() -> &'static TouchPanel {
    match &board().touch {
        table::Touch::Panel(p) => p,
        table::Touch::None => panic!("no touch panel"),
    }
}

/// The interrupt line, where there is one.
#[cfg(all(board_touch_int = "gpio", not(shared)))]
type Int = Flex<'static>;
#[cfg(not(any(board_touch_int = "gpio", shared)))]
type Int = ();
#[cfg(shared)]
type Int = Option<Flex<'static>>;

pub struct Touch {
    bus: &'static I2cBus,
    #[allow(dead_code)] // (a board without one)
    int: Int,
    /// (it remembers whether its firmware takes the reports' acknowledgement)
    #[cfg(board_touch = "cst92xx")]
    cst: cst92xx::Cst92xx<super::I2cDev>,
}

/// A GT911's INT at the level that picks its address, before the power-up's reset ends.
#[cfg(all(board_touch = "gt911", any(board_touch_int = "gpio", shared)))]
pub(super) fn strap(
    pin: impl esp_hal::gpio::OutputPin + esp_hal::gpio::InputPin + 'static,
) -> Flex<'static> {
    let mut int = Flex::new(pin);
    #[allow(irrefutable_let_patterns)] // (an image of GT911 boards)
    if let TouchChip::Gt911(_, high) = panel().chip {
        int.set_level(high.into());
        int.set_output_enable(true);
    }
    int
}

/// The line as an input.
#[cfg(any(board_touch_int = "gpio", shared))]
#[inline(always)]
fn listen(int: &mut Flex<'static>) {
    int.set_output_enable(false);
    int.apply_input_config(&esp_hal::gpio::InputConfig::default());
    int.set_input_enable(true);
}

/// A GT911's INT before the power-up, by [`strap`], where the board has one.
#[cfg(shared)]
pub(super) fn strapped() -> Option<Flex<'static>> {
    match &board().touch {
        #[cfg(board_touch = "gt911")]
        table::Touch::Panel(TouchPanel { chip: TouchChip::Gt911(..), .. }) => {
            desc::opt_pin(board().wires.touch_int).map(strap)
        }
        _ => None,
    }
}

/// The board's touch panel, on its own I2C bus or on the board's (`bus`).
#[cfg(shared)]
pub(super) fn find(bus: &'static I2cBus, strapped: Option<Flex<'static>>) -> Option<Touch> {
    use embassy_sync::mutex::Mutex;
    if matches!(board().touch, table::Touch::None) {
        return None;
    }
    let w = &board().wires;
    let bus = if w.touch_bus.khz != 0 {
        crate::mk_static!(I2cBus, Mutex::new(super::i2c_bus(&w.touch_bus)))
    } else {
        bus
    };
    Some(Touch::new(bus, strapped.or_else(|| desc::opt_pin(w.touch_int).map(Flex::new))))
}

impl Touch {
    /// The controller on the bus, after the power-up's reset; its interrupt (active low; none:
    /// it is read every 20 ms).
    #[allow(unused_mut)]
    pub(super) fn new(bus: &'static I2cBus, mut int: Int) -> Self {
        // (a GT911's INT stays an output, low, until `run` starts)
        #[cfg(all(board_touch_int = "gpio", not(shared), not(board_touch = "gt911")))]
        listen(&mut int);
        #[cfg(shared)]
        if let Some(int) = &mut int {
            match panel().chip {
                #[cfg(board_touch = "gt911")]
                TouchChip::Gt911(..) => {}
                #[allow(unreachable_patterns)]
                _ => listen(int),
            }
        }
        Self {
            bus,
            int,
            #[cfg(board_touch = "cst92xx")]
            cst: cst92xx::Cst92xx::new(super::I2cDev(bus), panel().addr),
        }
    }

    /// Before the first report: a GT911's INT low for 50 ms after its reset (linux
    /// `goodix_reset`), then an input; log what answers at the address.
    async fn start(&mut self) {
        let addr = panel().addr;
        match panel().chip {
            #[cfg(board_touch = "gt911")]
            TouchChip::Gt911(variant, _) => {
                #[cfg(all(board_touch_int = "gpio", not(shared)))]
                let int = Some(&mut self.int);
                #[cfg(not(any(board_touch_int = "gpio", shared)))]
                let int: Option<&mut esp_hal::gpio::Flex<'static>> = None;
                #[cfg(shared)]
                let int = self.int.as_mut();
                if let Some(int) = int {
                    int.set_low();
                    Timer::after(Duration::from_millis(50)).await;
                    #[cfg(any(board_touch_int = "gpio", shared))]
                    listen(int);
                }
                let mut bus = self.bus.lock().await;
                match gt911::Gt911::new(Locked(&mut bus), addr, variant).probe().await {
                    Ok(i) => log::info!(
                        "touch: GT911 {:?} at {addr:#04x}, {} x {}",
                        core::str::from_utf8(&i.product_id).unwrap_or("?"),
                        i.x_max,
                        i.y_max
                    ),
                    Err(e) => log::warn!("touch: no GT911 at {addr:#04x}: {e:?}"),
                }
            }
            #[cfg(board_touch = "cst816")]
            TouchChip::Cst816 => {
                let mut bus = self.bus.lock().await;
                match cst816::Cst816::new(Locked(&mut bus), addr).probe().await {
                    Ok(i) => log::info!("touch: {:?} at {addr:#04x}", i.variant),
                    // (asleep after its reset: it answers to a touch)
                    Err(e) => log::info!("touch: CST816 at {addr:#04x} not answering yet: {e:?}"),
                }
            }
            #[cfg(board_touch = "tt21100")]
            TouchChip::Tt21100 => {
                let mut bus = self.bus.lock().await;
                if let Err(e) = tt21100::Tt21100::new(Locked(&mut bus), addr).probe().await {
                    log::warn!("touch: no TT21100 at {addr:#04x}: {e:?}");
                }
            }
            // (debug-info mode, where current firmware reports; the legacy one back to normal)
            #[cfg(board_touch = "cst92xx")]
            TouchChip::Cst92xx => match self.cst.probe(&mut embassy_time::Delay).await {
                Ok(i) => log::info!(
                    "touch: {:?} project {:#06x} at {addr:#04x}, {} x {}",
                    i.variant,
                    i.project,
                    i.resolution.0,
                    i.resolution.1
                ),
                Err(e) => log::warn!("touch: no CST92xx at {addr:#04x}: {e:?}"),
            },
            #[cfg(board_touch = "cst3530")]
            TouchChip::Cst3530 => {
                let mut bus = self.bus.lock().await;
                if let Err(e) = cst3530::Cst3530::new(Locked(&mut bus), addr).start().await {
                    log::warn!("touch: no CST3530 at {addr:#04x}: {e:?}");
                }
            }
            #[cfg(board_touch = "st77922")]
            TouchChip::St77922 => {
                let mut bus = self.bus.lock().await;
                if let Err(e) = st77922::St77922::new(Locked(&mut bus), addr).probe().await {
                    log::warn!("touch: no ST77922 touch at {addr:#04x}: {e:?}");
                }
            }
            // (nothing to start)
            #[allow(unreachable_patterns)]
            _ => {
                let _ = addr;
            }
        }
    }

    /// The number of touches and the first point, in the screen's coordinates; `None` when the
    /// chip has nothing new or does not answer.
    async fn read(&mut self) -> Option<(u8, u16, u16)> {
        #[allow(unused_variables)] // (a CST92xx's driver has it)
        let addr = panel().addr;
        let (n, x, y) = {
            let mut bus = self.bus.lock().await;
            #[allow(unused_variables)]
            let i2c = Locked(&mut bus);
            match panel().chip {
                #[cfg(board_touch = "ft6336u")]
                TouchChip::Ft6336u => {
                    let t = ft6336u::Ft6336u::new(i2c, addr).read().await.ok()?;
                    (t.count, t.x, t.y)
                }
                #[cfg(board_touch = "cst816")]
                TouchChip::Cst816 => match cst816::Cst816::new(i2c, addr).read().await {
                    Ok(Some(rep)) => first(&rep.touches),
                    // in standby it does not answer: nobody touches it
                    Ok(None) => (0, 0, 0),
                    Err(_) => return None,
                },
                #[cfg(board_touch = "gt911")]
                TouchChip::Gt911(variant, _) => {
                    first(&gt911::Gt911::new(i2c, addr, variant).read::<1>().await.ok()??)
                }
                #[cfg(board_touch = "tt21100")]
                TouchChip::Tt21100 => {
                    first(&tt21100::Tt21100::new(i2c, addr).read::<1>().await.ok()??)
                }
                // (a read is also a step of its start-up walk: nothing new until a point packet)
                #[cfg(board_touch = "spd2010")]
                TouchChip::Spd2010 => first(
                    &spd2010::Spd2010::new(i2c, addr)
                        .read(&mut embassy_time::Delay)
                        .await
                        .ok()??,
                ),
                #[cfg(board_touch = "axs15231b")]
                TouchChip::Axs15231b => {
                    first(&axs15231b::Axs15231b::new(i2c, addr).read().await.ok()?)
                }
                // (one point is enough: the first record)
                #[cfg(board_touch = "st77922")]
                TouchChip::St77922 => first(&st77922::St77922::new(i2c, addr).read().await.ok()?),
                // (nothing new, or a frame with a bad checksum: keep the last)
                #[cfg(board_touch = "cst3530")]
                TouchChip::Cst3530 => first(&cst3530::Cst3530::new(i2c, addr).read().await.ok()??),
                #[cfg(board_touch = "cst92xx")]
                TouchChip::Cst92xx => {
                    drop(bus);
                    // (no new snapshot: an echoed acknowledgement)
                    first(&self.cst.read().await.ok()??)
                }
            }
        };
        if let Some(map) = &panel().map
            && n > 0
        {
            let (x, y) = map.apply(x, y);
            return Some((n, x, y));
        }
        Some((n, x, y))
    }

    /// Wait until the chip may have something: its interrupt low, or the next poll.
    async fn wait(&mut self) {
        #[cfg(all(board_touch_int = "gpio", not(shared)))]
        self.int.wait_for_low().await;
        #[cfg(shared)]
        if let Some(int) = &mut self.int {
            return int.wait_for_low().await;
        }
        #[cfg(any(not(board_touch_int = "gpio"), shared))]
        Timer::after(Duration::from_millis(20)).await;
    }

    /// The interrupt line says nothing is pending (or there is none to ask).
    fn idle(&self) -> bool {
        #[cfg(all(board_touch_int = "gpio", not(shared)))]
        return self.int.is_high();
        #[cfg(shared)]
        return self.int.as_ref().is_none_or(|int| int.is_high());
        #[cfg(not(any(board_touch_int = "gpio", shared)))]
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
                    (Some((n, x, y)), Held::None) if n > 0 && x < w() as u16 && y < panel().h => {
                        // (tests/boards.py: the panel's axes are the screen's)
                        #[cfg(feature = "bringup")]
                        log::info!("touch: down at {x} {y}");
                        if y < h() as u16 {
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
                            let third = (w() as u16 + 1) / 3;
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
                        let (x, y) = ((x as i16).min(w() as i16 - 1), (y as i16).min(h() as i16 - 1));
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
