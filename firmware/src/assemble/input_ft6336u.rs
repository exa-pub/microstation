//! An FT6336U touch panel; a panel taller than the screen has keys in the strip below it.
use embassy_time::{Duration, Instant, Timer};
use esp_hal::gpio::Input;
use ft6336u::Ft6336u;
use station::platform::{InputEvent, Key, TouchPhase};

use super::{
    H, I2cBus, W,
    desc::{ADDR_TOUCH, TOUCH_H},
};

pub type InputDev = Touch;

pub struct Touch {
    bus: &'static I2cBus,
    int: Input<'static>,
}

impl Touch {
    /// The controller on the bus, its interrupt (active low, a level while a finger is down).
    pub(super) fn new(bus: &'static I2cBus, int: impl esp_hal::gpio::InputPin + 'static) -> Self {
        Self {
            bus,
            int: Input::new(int, esp_hal::gpio::InputConfig::default()),
        }
    }

    /// Number of touches and the first point (registers 0x02..0x06).
    async fn read(&mut self) -> Option<(u8, u16, u16)> {
        let t = Ft6336u::new(super::Locked(&mut *self.bus.lock().await), ADDR_TOUCH)
            .read()
            .await
            .ok()?;
        Some((t.count, t.x, t.y))
    }

    /// Turn the controller's reports into input events, forever.
    ///
    /// INT is a level: low while a finger is down (and until the lift-off report has been
    /// read). So: wait for low without polling, then read reports every 10 ms until the touch
    /// count is 0. A touch that starts on the screen is a touch (clamped to the screen if it
    /// slides off); one that starts in the strip below is key A, B or C by thirds.
    /// Events are stamped with the time they are read (`emit`'s second argument).
    pub async fn run(mut self, mut emit: impl AsyncFnMut(InputEvent, Instant)) -> ! {
        #[derive(Clone, Copy, PartialEq)]
        enum Held {
            None,
            Screen(i16, i16),
            Key(Key),
        }
        let mut held = Held::None;
        loop {
            self.int.wait_for_low().await;
            loop {
                let report = self.read().await;
                match (report, held) {
                    (Some((n, x, y)), Held::None) if n > 0 && x < W as u16 && y < TOUCH_H => {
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
                            let key = match x {
                                0..=106 => Key::A,
                                107..=213 => Key::B,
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
                if matches!(report, Some((0, _, _))) || (report.is_none() && self.int.is_high()) {
                    break;
                }
                Timer::after(Duration::from_millis(10)).await;
            }
        }
    }
}
