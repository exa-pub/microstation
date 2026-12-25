//! A touch panel and keys (a knob and its push) as one input device: both run side by side
//! and hand their events to the same queue.
use embassy_time::Instant;
use station::platform::InputEvent;

use super::{keys::Keys, touch::Touch};

pub type InputDev = Both;

#[cfg(not(shared))]
pub struct Both {
    pub touch: Touch,
    pub keys: Keys,
}
/// (a shared image: a board may have one of them)
#[cfg(shared)]
pub struct Both {
    pub touch: Option<Touch>,
    pub keys: Option<Keys>,
}

impl Both {
    /// Both devices' events, forever.
    pub async fn run(self, emit: impl AsyncFnMut(InputEvent, Instant) + Clone) -> ! {
        #[cfg(shared)]
        embassy_futures::join::join(
            async {
                if let Some(touch) = self.touch {
                    touch.run(emit.clone()).await;
                }
            },
            async {
                if let Some(keys) = self.keys {
                    keys.run(emit.clone()).await;
                }
            },
        )
        .await;
        #[cfg(shared)]
        core::future::pending::<()>().await;
        #[cfg(not(shared))]
        embassy_futures::join::join(self.touch.run(emit.clone()), self.keys.run(emit)).await;
        unreachable!()
    }
}
