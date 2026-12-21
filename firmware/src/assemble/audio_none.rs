//! A board without microphone and speaker (yet: the ESP32-P4 boards' codecs): both are absent,
//! as the station expects of a device that is not there.
use station::platform::{AudioError, AudioIn, AudioOut, MicStream, SpeakerStream};

/// No board tasks on the APP core.
pub struct AppCore;

pub fn spawn_app_core(_spawner: embassy_executor::Spawner, _parts: AppCore) {}

pub struct Mic;
pub struct Speaker;

/// A stream that cannot be opened.
pub enum Never {}

impl MicStream for Never {
    async fn read(&mut self, _buf: &mut [i16]) -> Result<usize, AudioError> {
        match *self {}
    }
}

impl SpeakerStream for Never {
    async fn write(&mut self, _pcm: &[i16]) -> Result<(), AudioError> {
        match *self {}
    }
    async fn drain(&mut self) -> Result<(), AudioError> {
        match *self {}
    }
}

impl AudioIn for Mic {
    type Stream<'a> = Never;
    async fn open(&mut self, _rate_hz: u32) -> Result<Never, AudioError> {
        Err(AudioError::Absent)
    }
}

impl AudioOut for Speaker {
    type Stream<'a> = Never;
    async fn open(&mut self, _rate_hz: u32) -> Result<Never, AudioError> {
        Err(AudioError::Absent)
    }
    fn set_volume(&mut self, _percent: u8) {}
}
