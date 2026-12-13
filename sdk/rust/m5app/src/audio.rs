//! Sound: tones, PCM/WAV playback, microphone recording. Samples are 16-bit mono.
//! Volume is 0..100. Check `sys::caps()` for `speaker` / `mic`.

use crate::{check, raw, Result};

/// Queues a beep and returns at once (tones play one after another).
pub fn tone(freq_hz: u32, ms: u32, volume: u32) {
    unsafe {
        raw::tone(freq_hz as i32, ms as i32, volume as i32);
    }
}

/// Queues samples for playback at `rate_hz` (8000..48000). Returns when queued.
pub fn play_pcm(samples: &[i16], rate_hz: u32, volume: u32) -> Result<()> {
    check(unsafe {
        raw::play_pcm(
            samples.as_ptr() as *const u8,
            samples.len() * 2,
            rate_hz as i32,
            volume as i32,
        )
    })
    .map(|_| ())
}

/// Queues a WAV image (PCM 16-bit mono) held in memory.
pub fn play_wav(wav: &[u8], volume: u32) -> Result<()> {
    check(unsafe { raw::play_wav(wav.as_ptr(), wav.len(), volume as i32) }).map(|_| ())
}

/// Starts playing a WAV file.
pub fn play_file(path: &str, volume: u32) -> Result<()> {
    check(unsafe { raw::play_file(path.as_ptr(), path.len(), volume as i32) }).map(|_| ())
}

/// Waits until everything queued has been played.
pub fn wait() {
    unsafe {
        raw::audio_wait(-1);
    }
}

/// Waits up to `timeout_ms`; `true` if playback finished.
pub fn wait_timeout(timeout_ms: u32) -> bool {
    unsafe { raw::audio_wait(timeout_ms as i32) > 0 }
}

/// Stops playback and drops queued audio.
pub fn stop() {
    unsafe {
        raw::audio_stop();
    }
}

/// Records the microphone at `rate_hz` until `out` is full or `max_ms` passed.
/// Returns the number of samples recorded.
pub fn record(out: &mut [i16], rate_hz: u32, max_ms: u32) -> Result<usize> {
    check(unsafe {
        raw::record(
            out.as_mut_ptr() as *mut u8,
            out.len() * 2,
            rate_hz as i32,
            max_ms as i32,
        )
    })
    .map(|n| n as usize / 2)
}

/// Records up to `max_ms` into a WAV file. Returns the milliseconds recorded.
pub fn record_file(path: &str, rate_hz: u32, max_ms: u32) -> Result<u32> {
    check(unsafe { raw::record_file(path.as_ptr(), path.len(), rate_hz as i32, max_ms as i32) })
        .map(|n| n as u32)
}
