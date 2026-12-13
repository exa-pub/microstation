//! Input events travel from the board's touch/key task to the UI task through a channel, which
//! makes `Input::next` trivially cancel-safe.
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, channel::Channel};
use embassy_time::Instant;
use station::platform::{Injector, Input, InputEvent};

/// Events with the time they happened (the UI task may consume them much later).
pub static EVENTS: Channel<CriticalSectionRawMutex, (InputEvent, Instant), 16> = Channel::new();

pub struct ChannelInput;

impl Input for ChannelInput {
    async fn next(&mut self) -> (InputEvent, Instant) {
        EVENTS.receive().await
    }
}

/// Synthetic input from the shell (`tap`, `key`, `/dev/touch`): into the same queue.
pub struct ChannelInject;

impl Injector for ChannelInject {
    async fn inject(&self, event: InputEvent) {
        EVENTS.send((event, Instant::now())).await
    }
}
