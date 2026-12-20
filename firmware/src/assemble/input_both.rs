//! A touch panel and keys (a knob and its push) as one input device: both run side by side
//! and hand their events to the same queue.
use embassy_time::Instant;
use station::platform::InputEvent;

use super::{keys::Keys, touch::Touch};

pub type InputDev = Both;

pub struct Both {
    pub touch: Touch,
    pub keys: Keys,
}

impl Both {
    /// Both devices' events, forever.
    pub async fn run(self, emit: impl AsyncFnMut(InputEvent, Instant) + Clone) -> ! {
        embassy_futures::join::join(self.touch.run(emit.clone()), self.keys.run(emit)).await;
        unreachable!()
    }
}
