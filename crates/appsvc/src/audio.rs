//! Sound for apps: a bounded playback queue served by one player task, and recording inside a
//! single host call.
//!
//! Lease rules (what "an app cannot hold the speaker or the microphone" means here):
//! * The speaker stream exists only while something is queued; the player opens it, plays,
//!   drains and drops it. An app never owns a stream.
//! * The microphone stream exists only inside one `record` / `record_file` call (at most
//!   `Limits::max_record_ms`), and is dropped when the call ends or the app is killed.
//! * [`crate::AppService::set_audio_enabled`]`(false)` revokes both at once: the queue is
//!   emptied, the player drops its stream within one 16 ms chunk, a recording in flight
//!   returns what it has, and every audio call answers `BUSY` until audio is enabled again.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use embassy_futures::select::{select, Either};
use vfs::{File, OpenFlags, Vfs};

use crate::manager::Service;
use crate::platform::{AudioError, AudioOut, Platform, SpeakerStream};
use crate::shared::Watch;

/// Samples handed to the device per write (16 ms at 16 kHz).
pub(crate) const CHUNK: usize = 256;
/// Tones that may wait in the queue.
const MAX_SEGMENTS: usize = 32;

/// One thing to play.
pub(crate) enum Segment {
    Tone {
        freq_hz: u32,
        ms: u32,
        volume: u8,
    },
    Pcm {
        rate_hz: u32,
        volume: u8,
        data: Vec<i16>,
    },
    /// A WAV file (absolute VFS path), streamed.
    File {
        path: String,
        volume: u8,
    },
}

/// The playback queue.
pub(crate) struct AudioQueue {
    q: RefCell<VecDeque<Segment>>,
    samples: Cell<usize>,
    /// Id of the app whose sound is queued or playing (0 = nobody).
    owner: Cell<u32>,
    playing: Cell<bool>,
    /// Bumped by stop and revoke: whatever is in flight for an older epoch is abandoned.
    epoch: Cell<u32>,
    pub(crate) watch: Watch,
}

impl AudioQueue {
    pub(crate) const fn new() -> Self {
        AudioQueue {
            q: RefCell::new(VecDeque::new()),
            samples: Cell::new(0),
            owner: Cell::new(0),
            playing: Cell::new(false),
            epoch: Cell::new(0),
            watch: Watch::new(),
        }
    }

    pub(crate) fn epoch(&self) -> u32 {
        self.epoch.get()
    }

    /// Drops everything queued and makes the player let go of the speaker.
    pub(crate) fn stop(&self) {
        self.q.borrow_mut().clear();
        self.samples.set(0);
        self.owner.set(0);
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.watch.notify();
    }

    /// Stops the sound of one app (no-op if another app owns the queue).
    pub(crate) fn stop_for(&self, app: u32) {
        if self.owner.get() == app {
            self.stop();
        }
    }

    /// Nothing queued and nothing playing for `app`.
    pub(crate) fn idle_for(&self, app: u32) -> bool {
        self.owner.get() != app || (self.q.borrow().is_empty() && !self.playing.get())
    }

    /// The player holds no stream.
    pub(crate) fn released(&self) -> bool {
        !self.playing.get()
    }

    /// Makes `app` the owner; sound queued by another app is dropped.
    fn claim(&self, app: u32) {
        if self.owner.get() != app {
            if self.owner.get() != 0 {
                self.stop();
            }
            self.owner.set(app);
        }
    }

    /// Queues a segment; `false` if there is no room (tones and files are counted, PCM is
    /// bounded by the caller through [`AudioQueue::room`]).
    pub(crate) fn push(&self, app: u32, seg: Segment) -> bool {
        self.claim(app);
        let mut q = self.q.borrow_mut();
        if !matches!(seg, Segment::Pcm { .. }) && q.len() >= MAX_SEGMENTS {
            return false;
        }
        if let Segment::Pcm { data, .. } = &seg {
            self.samples.set(self.samples.get() + data.len());
        }
        q.push_back(seg);
        drop(q);
        self.watch.notify();
        true
    }

    /// PCM samples that may still be queued under `cap`.
    pub(crate) fn room(&self, app: u32, cap: usize) -> usize {
        if self.owner.get() != app {
            return cap;
        }
        cap.saturating_sub(self.samples.get())
    }

    fn pop(&self) -> Option<Segment> {
        let seg = self.q.borrow_mut().pop_front()?;
        if let Segment::Pcm { data, .. } = &seg {
            self.samples
                .set(self.samples.get().saturating_sub(data.len()));
        }
        self.watch.notify();
        Some(seg)
    }

    fn is_empty(&self) -> bool {
        self.q.borrow().is_empty()
    }
}

/// The device rate for a source rate: the same if the device has it, else the next higher one,
/// else the highest.
pub(crate) fn pick_rate(rates: &[u32], want: u32) -> Option<u32> {
    if rates.contains(&want) {
        return Some(want);
    }
    rates
        .iter()
        .copied()
        .filter(|r| *r >= want)
        .min()
        .or(rates.iter().copied().max())
}

/// Streaming linear resampler from `num` Hz to `den` Hz.
pub(crate) struct Lerp {
    num: u32,
    den: u32,
    acc: u32,
    prev: i16,
    primed: bool,
}

impl Lerp {
    pub(crate) fn new(from_hz: u32, to_hz: u32) -> Self {
        Lerp {
            num: from_hz.max(1),
            den: to_hz.max(1),
            acc: 0,
            prev: 0,
            primed: false,
        }
    }

    /// Most output samples one input sample can produce.
    pub(crate) fn max_per_input(&self) -> usize {
        (self.den / self.num) as usize + 1
    }

    /// Feeds one input sample; output samples are written to `out[*n..]`.
    pub(crate) fn push(&mut self, cur: i16, out: &mut [i16], n: &mut usize) {
        if !self.primed {
            self.prev = cur;
            self.primed = true;
            return;
        }
        while self.acc < self.den && *n < out.len() {
            let d = cur as i64 - self.prev as i64;
            out[*n] = (self.prev as i64 + d * self.acc as i64 / self.den as i64) as i16;
            *n += 1;
            self.acc += self.num;
        }
        self.acc = self.acc.saturating_sub(self.den);
        self.prev = cur;
    }
}

/// Sine of a 32-bit phase, about ±32767 (parabolic approximation, harmonics below -40 dB).
fn sine(phase: u32) -> i32 {
    let t = (phase >> 16) as u16 as i16 as i32;
    let y = (4 * t * (32768 - t.abs())) >> 15;
    // One refinement step: y + 0.225 * (y*|y| - y).
    let y = y + (((y * y.abs()) >> 15) - y) * 225 / 1000;
    y.clamp(-32767, 32767)
}

fn scale(sample: i32, volume: u8) -> i16 {
    (sample * volume.min(100) as i32 / 100).clamp(-32768, 32767) as i16
}

/// What the player is rendering.
enum Source {
    Tone {
        phase: u32,
        step: u32,
        done: u32,
        total: u32,
        ramp: u32,
        volume: u8,
    },
    Pcm {
        data: Vec<i16>,
        pos: usize,
        lerp: Lerp,
        volume: u8,
    },
    File {
        file: File,
        left: u64,
        channels: u16,
        bits: u16,
        lerp: Lerp,
        volume: u8,
    },
}

/// Parses the head of a WAV file; returns `(rate, channels, bits, data offset, data length)`.
pub(crate) fn wav_head(head: &[u8], file_len: u64) -> Option<(u32, u16, u16, u64, u64)> {
    let info = apprt::wav::parse(head)?;
    if !(matches!(info.bits, 8 | 16) && matches!(info.channels, 1 | 2)) {
        return None;
    }
    if !(4000..=48_000).contains(&info.rate_hz) {
        return None;
    }
    // The parser clips the data length to the bytes it was given: take the size field.
    let size_at = info.data_start.checked_sub(4)?;
    let declared = u32::from_le_bytes(head.get(size_at..size_at + 4)?.try_into().ok()?) as u64;
    let available = file_len.saturating_sub(info.data_start as u64);
    Some((
        info.rate_hz,
        info.channels,
        info.bits,
        info.data_start as u64,
        declared.min(available),
    ))
}

impl Source {
    async fn open(seg: Segment, vfs: &Vfs, dev_rate: u32) -> Option<Source> {
        Some(match seg {
            Segment::Tone {
                freq_hz,
                ms,
                volume,
            } => {
                let total = (ms as u64 * dev_rate as u64 / 1000) as u32;
                Source::Tone {
                    phase: 0,
                    step: ((freq_hz as u64) << 32).checked_div(dev_rate as u64)? as u32,
                    done: 0,
                    total,
                    // 4 ms fade in and out, so that tones do not click.
                    ramp: (dev_rate / 250).min(total / 2).max(1),
                    volume,
                }
            }
            Segment::Pcm {
                rate_hz,
                volume,
                data,
            } => Source::Pcm {
                data,
                pos: 0,
                lerp: Lerp::new(rate_hz, dev_rate),
                volume,
            },
            Segment::File { path, volume } => {
                let file = vfs.open(&path, OpenFlags::READ).await.ok()?;
                let len = file.stat().await.ok()?.size;
                let mut head = [0u8; 256];
                let n = file.read_full(&mut head).await.ok()?;
                let (rate, channels, bits, start, left) = wav_head(&head[..n], len)?;
                file.seek(vfs::SeekFrom::Start(start)).await.ok()?;
                Source::File {
                    file,
                    left,
                    channels,
                    bits,
                    lerp: Lerp::new(rate, dev_rate),
                    volume,
                }
            }
        })
    }

    /// Renders the next samples; 0 = the source is finished.
    async fn fill(&mut self, out: &mut [i16; CHUNK]) -> usize {
        match self {
            Source::Tone {
                phase,
                step,
                done,
                total,
                ramp,
                volume,
            } => {
                let n = (*total - *done).min(CHUNK as u32) as usize;
                for o in out.iter_mut().take(n) {
                    let edge = (*done).min(*total - *done).min(*ramp);
                    let v = sine(*phase) / 2 * edge as i32 / *ramp as i32;
                    *o = scale(v, *volume);
                    *phase = phase.wrapping_add(*step);
                    *done += 1;
                }
                n
            }
            Source::Pcm {
                data,
                pos,
                lerp,
                volume,
            } => {
                let mut n = 0;
                let per = lerp.max_per_input();
                while *pos < data.len() && n + per <= CHUNK {
                    lerp.push(data[*pos], out, &mut n);
                    *pos += 1;
                }
                for o in out.iter_mut().take(n) {
                    *o = scale(*o as i32, *volume);
                }
                if n == 0 && *pos < data.len() {
                    // Cannot happen (per <= 13 <= CHUNK); never report a stuck source as live.
                    *pos = data.len();
                }
                n
            }
            Source::File {
                file,
                left,
                channels,
                bits,
                lerp,
                volume,
            } => {
                let frame = (*channels as usize) * (*bits as usize / 8);
                let per = lerp.max_per_input();
                let mut n = 0;
                let mut raw = [0u8; 256];
                // One read per fill keeps the latency of a stop low; loop only while the
                // resampler has not produced anything yet (priming, downsampling).
                while n == 0 && *left >= frame as u64 {
                    let frames = (raw.len() / frame)
                        .min((*left / frame as u64) as usize)
                        .min((CHUNK / per).max(1));
                    let want = frames * frame;
                    let got = match file.read_full(&mut raw[..want]).await {
                        Ok(g) => g - g % frame,
                        Err(_) => 0,
                    };
                    if got == 0 {
                        *left = 0;
                        break;
                    }
                    *left -= got as u64;
                    for f in raw[..got].chunks_exact(frame) {
                        let mut sum = 0i32;
                        for ch in f.chunks_exact(*bits as usize / 8) {
                            sum += if *bits == 8 {
                                (ch[0] as i32 - 128) << 8
                            } else {
                                i16::from_le_bytes([ch[0], ch[1]]) as i32
                            };
                        }
                        let mono = (sum / *channels as i32) as i16;
                        if n + per <= CHUNK {
                            lerp.push(mono, out, &mut n);
                        }
                    }
                }
                for o in out.iter_mut().take(n) {
                    *o = scale(*o as i32, *volume);
                }
                n
            }
        }
    }
}

enum Stage {
    /// Queue empty and drained.
    Done,
    /// The next segment needs another device rate.
    Reopen,
    /// Stopped or revoked.
    Aborted,
    /// The device failed.
    Failed,
}

impl<P: Platform> Service<P> {
    fn segment_rate(&self, seg: &Segment) -> u32 {
        let rates = self.board.speaker_rates;
        let want = match seg {
            Segment::Pcm { rate_hz, .. } => *rate_hz,
            // Tones and files are rendered at (or resampled to) a common rate.
            _ => 16_000,
        };
        pick_rate(rates, want).unwrap_or(16_000)
    }

    pub(crate) async fn audio_aborted(&self, epoch: u32) {
        loop {
            let seen = self.audio.watch.gen();
            if self.audio.epoch() != epoch {
                return;
            }
            self.audio.watch.changed(seen).await;
        }
    }

    /// The player: owns the speaker stream while there is something to play.
    pub(crate) async fn audio_task(&self) -> ! {
        loop {
            let seen = self.audio.watch.gen();
            if self.audio.is_empty() {
                self.audio.watch.changed(seen).await;
                continue;
            }
            let epoch = self.audio.epoch();
            self.audio.playing.set(true);
            {
                let mut dev = self.audio_out.lock().await;
                loop {
                    let Some(rate) = self
                        .audio
                        .q
                        .borrow()
                        .front()
                        .map(|seg| self.segment_rate(seg))
                    else {
                        break;
                    };
                    if self.audio.epoch() != epoch {
                        break;
                    }
                    let stage = match dev.open(rate).await {
                        Ok(mut stream) => self.play_at(&mut stream, rate, epoch).await,
                        Err(e) => {
                            log::debug!("apps: speaker unavailable: {e}");
                            Stage::Failed
                        }
                    };
                    match stage {
                        Stage::Reopen => continue,
                        Stage::Failed => {
                            // Whatever was queued cannot be played now; do not spin on it.
                            if self.audio.epoch() == epoch {
                                self.audio.stop();
                            }
                            break;
                        }
                        Stage::Done | Stage::Aborted => break,
                    }
                }
            }
            self.audio.playing.set(false);
            self.audio.watch.notify();
        }
    }

    async fn play_at<S: SpeakerStream>(&self, stream: &mut S, rate: u32, epoch: u32) -> Stage {
        let mut buf = [0i16; CHUNK];
        loop {
            if self.audio.epoch() != epoch {
                return Stage::Aborted;
            }
            let next = self
                .audio
                .q
                .borrow()
                .front()
                .map(|seg| self.segment_rate(seg));
            match next {
                None => {
                    return match select(stream.drain(), self.audio_aborted(epoch)).await {
                        Either::First(Ok(())) => Stage::Done,
                        Either::First(Err(_)) => Stage::Failed,
                        Either::Second(()) => Stage::Aborted,
                    };
                }
                Some(r) if r != rate => {
                    let _ = select(stream.drain(), self.audio_aborted(epoch)).await;
                    return Stage::Reopen;
                }
                Some(_) => {}
            }
            let Some(seg) = self.audio.pop() else {
                continue;
            };
            let Some(mut source) = Source::open(seg, &self.vfs, rate).await else {
                continue;
            };
            loop {
                let n = source.fill(&mut buf).await;
                if n == 0 {
                    break;
                }
                match select(stream.write(&buf[..n]), self.audio_aborted(epoch)).await {
                    Either::First(Ok(())) => {}
                    Either::First(Err(AudioError::Busy)) => return Stage::Aborted,
                    Either::First(Err(_)) => return Stage::Failed,
                    Either::Second(()) => return Stage::Aborted,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn rate_selection() {
        assert_eq!(pick_rate(&[16_000, 24_000], 16_000), Some(16_000));
        assert_eq!(pick_rate(&[16_000, 24_000], 8000), Some(16_000));
        assert_eq!(pick_rate(&[16_000, 24_000], 22_050), Some(24_000));
        assert_eq!(pick_rate(&[16_000, 24_000], 48_000), Some(24_000));
        assert_eq!(pick_rate(&[], 16_000), None);
    }

    fn resample(from: u32, to: u32, input: &[i16]) -> Vec<i16> {
        let mut l = Lerp::new(from, to);
        let mut out = vec![0i16; input.len() * l.max_per_input() + 4];
        let mut n = 0;
        for &s in input {
            l.push(s, &mut out, &mut n);
        }
        out.truncate(n);
        out
    }

    #[test]
    fn resampler_keeps_length_ratio_and_shape() {
        let ramp: Vec<i16> = (0..1000).map(|i| (i * 10) as i16).collect();
        assert_eq!(resample(16_000, 16_000, &ramp), ramp[..999]);
        let up = resample(8000, 24_000, &ramp);
        assert!((2990..=3000).contains(&up.len()), "{}", up.len());
        // A ramp stays a ramp.
        assert!(up.windows(2).all(|w| w[1] >= w[0] && w[1] - w[0] <= 4));
        let down = resample(48_000, 16_000, &ramp);
        assert!((331..=334).contains(&down.len()), "{}", down.len());
        assert!(down.windows(2).all(|w| w[1] - w[0] == 30));
    }

    #[test]
    fn sine_is_a_sine() {
        assert_eq!(sine(0), 0);
        assert!((32_000..=32_767).contains(&sine(1 << 30)));
        assert!((-32_767..=-32_000).contains(&sine(3 << 30)));
        // Close to the real thing everywhere (within 0.2 % of full scale).
        for i in 0..256u32 {
            let want = (libm_sin(i as f64 / 256.0 * core::f64::consts::TAU) * 32767.0) as i32;
            assert!(
                (sine(i << 24) - want).abs() < 80,
                "{i}: {} vs {want}",
                sine(i << 24)
            );
        }
    }

    fn libm_sin(x: f64) -> f64 {
        std::primitive::f64::sin(x)
    }

    #[test]
    fn wav_header() {
        let mut w = Vec::new();
        w.extend_from_slice(b"RIFF\0\0\0\0WAVEfmt ");
        w.extend_from_slice(&16u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes());
        w.extend_from_slice(&2u16.to_le_bytes());
        w.extend_from_slice(&22_050u32.to_le_bytes());
        w.extend_from_slice(&88_200u32.to_le_bytes());
        w.extend_from_slice(&4u16.to_le_bytes());
        w.extend_from_slice(&16u16.to_le_bytes());
        w.extend_from_slice(b"data");
        w.extend_from_slice(&40_000u32.to_le_bytes());
        assert_eq!(wav_head(&w, 44 + 40_000), Some((22_050, 2, 16, 44, 40_000)));
        // A file shorter than it claims.
        assert_eq!(wav_head(&w, 44 + 100), Some((22_050, 2, 16, 44, 100)));
        assert_eq!(wav_head(&w[..30], 30), None);
    }

    #[test]
    fn queue_ownership_and_bounds() {
        let q = AudioQueue::new();
        assert!(q.idle_for(1));
        assert!(q.push(
            1,
            Segment::Pcm {
                rate_hz: 16_000,
                volume: 50,
                data: vec![0; 1000]
            }
        ));
        assert_eq!(q.room(1, 1500), 500);
        assert!(!q.idle_for(1));
        // Another app takes over: the first one's sound is gone.
        let epoch = q.epoch();
        assert!(q.push(
            2,
            Segment::Tone {
                freq_hz: 440,
                ms: 100,
                volume: 50
            }
        ));
        assert_ne!(q.epoch(), epoch);
        assert!(q.idle_for(1));
        assert_eq!(q.room(2, 1500), 1500);
        for _ in 0..MAX_SEGMENTS {
            q.push(
                2,
                Segment::Tone {
                    freq_hz: 440,
                    ms: 100,
                    volume: 50,
                },
            );
        }
        assert_eq!(q.q.borrow().len(), MAX_SEGMENTS);
        q.stop_for(1);
        assert!(!q.is_empty());
        q.stop_for(2);
        assert!(q.is_empty());
    }
}
