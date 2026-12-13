//! The call replay bench: a call's capture (the microphone as captured, the speaker's signal,
//! the call's events) through the station's uplink chain on the host, deterministically, and
//! what it is measured by. Why and what the numbers mean: `docs/decisions/call-replay.md`.

pub mod capture;
mod clock;
pub mod metrics;
pub mod replay;
mod server;
pub mod synth;

pub use capture::Capture;
pub use metrics::{measure, Metrics};

/// Replays `cap` and measures it.
pub fn bench(cap: &Capture) -> (replay::Outcome, Metrics) {
    let out = replay::run(cap);
    let m = measure(&out, cap.header.mic_rate, cap.header.duplex != 0);
    (out, m)
}
