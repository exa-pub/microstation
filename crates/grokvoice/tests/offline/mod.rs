//! A connector, an RNG and a clock for the tests that run a session over an in-memory stream
//! (each test file brings its own stream).

use embedded_io_async::{Read, Write};
use grokvoice::{Clock, Connector, Rng, RxOffload, Target};

/// Hands out its one stream, then refuses.
pub struct OneShot<S>(pub Option<S>);

impl<S: Read + Write + RxOffload> Connector for OneShot<S> {
    type Stream = S;
    type Error = &'static str;

    async fn connect(&mut self, _target: &Target<'_>) -> Result<S, &'static str> {
        self.0.take().ok_or("already connected")
    }
}

pub struct Xorshift(pub u64);

impl Rng for Xorshift {
    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            *b = self.0 as u8;
        }
    }
}

/// The wall clock is never set.
pub struct NoClock;

impl Clock for NoClock {
    fn unix_millis(&self) -> u64 {
        0
    }
}
