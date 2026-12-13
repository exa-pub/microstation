//! A call's uplink, prepared by the audio task: the way of its frames from that task (the
//! UI core) to the call (the network core).
//!
//! While a call holds the microphone it does not want samples but frames that are ready to
//! be sent (`convo::MicPath`: high-pass, level figures, resampling, base64, the speech
//! detector — a seventh of the network core's time when that core did it, measured while
//! a call read the rest of a cut-off answer). The audio task makes them, 20 ms each, and
//! puts them here; `voice::chat::MicLease` takes them out.
//!
//! One writer and one reader on different cores. The frames lie in a block of PSRAM that
//! is reserved once (23 kB, at the first call); the two positions, the mode and the wake-up
//! are in this struct, which is part of [`crate::Shared`]: internal RAM (ARCHITECTURE §5a
//! addendum: what both cores count with must not be in PSRAM).
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU8, Ordering};

use convo::WireFrame;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex as Cs;
use embassy_sync::signal::Signal;

/// Frames that may wait for the call: 320 ms. (The call's task is kept for up to 0.2 s by a
/// TLS handshake of another connection; the microphone's own ring holds as much again.)
const SLOTS: usize = 16;
/// Characters of a frame (20 ms at the wire rate are 1280), behind a head of 12 bytes.
pub const CHARS: usize = 1408;
const HEAD: usize = 12;
const SLOT: usize = HEAD + CHARS;

/// The audio task makes frames (otherwise: samples into `pcm_in`).
pub const ON: u8 = 1;
/// ... for a new call: the path starts anew.
pub const NEW: u8 = 2;
/// ... after the microphone was taken again: the high-pass starts anew.
pub const REOPENED: u8 = 4;
/// ... with the level control in front.
pub const LEVEL: u8 = 8;

pub struct MicWire {
    mode: AtomicU8,
    buf: AtomicPtr<u8>,
    written: AtomicU32,
    read: AtomicU32,
    dropped: AtomicU32,
    /// For the log: the level control's gain in dB and its noise floor.
    level: AtomicU32,
    news: Signal<Cs, ()>,
}

impl Default for MicWire {
    fn default() -> Self {
        Self::new()
    }
}

impl MicWire {
    pub const fn new() -> Self {
        Self {
            mode: AtomicU8::new(0),
            buf: AtomicPtr::new(core::ptr::null_mut()),
            written: AtomicU32::new(0),
            read: AtomicU32::new(0),
            dropped: AtomicU32::new(0),
            level: AtomicU32::new(0),
            news: Signal::new(),
        }
    }

    // ---------------------------------------------------------------- the call's side

    /// From now on the audio task makes frames. What waits from before is dropped.
    pub fn start(&self, flags: u8) {
        if self.buf.load(Ordering::Relaxed).is_null() {
            let block = alloc::vec![0u8; SLOTS * SLOT].leak();
            self.buf.store(block.as_mut_ptr(), Ordering::Release);
        }
        self.read
            .store(self.written.load(Ordering::Acquire), Ordering::Relaxed);
        self.mode.store(ON | flags, Ordering::Release);
    }

    /// Samples again.
    pub fn stop(&self) {
        self.mode.store(0, Ordering::Release);
    }

    /// The next frame, its characters in `out`. A frame without samples: the capture has
    /// ended. Cancel-safe.
    pub async fn pop(&self, out: &mut [u8]) -> WireFrame {
        loop {
            let read = self.read.load(Ordering::Relaxed);
            if self.written.load(Ordering::Acquire) != read {
                let buf = self.buf.load(Ordering::Acquire);
                let mut head = [0u8; HEAD];
                let frame = {
                    // SAFETY: the block exists (a frame was written), the slot is inside
                    // it, and the writer does not touch a slot between `read` and `written`
                    let slot = unsafe { buf.add(read as usize % SLOTS * SLOT) };
                    unsafe { core::ptr::copy_nonoverlapping(slot, head.as_mut_ptr(), HEAD) };
                    let u = |i: usize| u16::from_le_bytes([head[i], head[i + 1]]);
                    let frame = WireFrame {
                        chars: u(0).min(CHARS as u16).min(out.len() as u16),
                        wire_samples: u(2),
                        samples: u(4),
                        peak: u(6),
                        rms: u(8),
                        speech: head[10] != 0,
                        active: head[11] != 0,
                    };
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            slot.add(HEAD),
                            out.as_mut_ptr(),
                            frame.chars as usize,
                        )
                    };
                    frame
                };
                self.read.store(read.wrapping_add(1), Ordering::Release);
                return frame;
            }
            self.news.wait().await;
        }
    }

    /// (frames lost because the call did not take them in time, gain in dB, noise floor)
    pub fn stats(&self) -> (u32, i32, u32) {
        let level = self.level.load(Ordering::Relaxed);
        (
            self.dropped.swap(0, Ordering::Relaxed),
            (level >> 16) as i16 as i32,
            level & 0xffff,
        )
    }

    // ---------------------------------------------------------- the audio task's side

    pub fn mode(&self) -> u8 {
        self.mode.load(Ordering::Acquire)
    }

    /// The audio task has seen `NEW` and `REOPENED`.
    pub fn seen(&self, flags: u8) {
        self.mode.fetch_and(!flags, Ordering::AcqRel);
    }

    pub fn note_level(&self, gain_db: i32, noise_floor: u16) {
        self.level.store(
            ((gain_db as i16 as u16 as u32) << 16) | u32::from(noise_floor),
            Ordering::Relaxed,
        );
    }

    /// A frame for the call; `false`: no room (the call is away), the frame is lost.
    pub fn push(&self, frame: &WireFrame, chars: &[u8]) -> bool {
        let buf = self.buf.load(Ordering::Acquire);
        let written = self.written.load(Ordering::Relaxed);
        let waiting = written.wrapping_sub(self.read.load(Ordering::Acquire)) as usize;
        if buf.is_null() || waiting >= SLOTS || chars.len() > CHARS {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let mut head = [0u8; HEAD];
        for (i, v) in [
            chars.len() as u16,
            frame.wire_samples,
            frame.samples,
            frame.peak,
            frame.rms,
        ]
        .iter()
        .enumerate()
        {
            head[2 * i..2 * i + 2].copy_from_slice(&v.to_le_bytes());
        }
        head[10] = frame.speech as u8;
        head[11] = frame.active as u8;
        // SAFETY: the slot is inside the block and behind `written`: the reader does not
        // look at it before the position below is stored
        unsafe {
            let slot = buf.add(written as usize % SLOTS * SLOT);
            core::ptr::copy_nonoverlapping(head.as_ptr(), slot, HEAD);
            core::ptr::copy_nonoverlapping(chars.as_ptr(), slot.add(HEAD), chars.len());
        }
        self.written
            .store(written.wrapping_add(1), Ordering::Release);
        self.news.signal(());
        true
    }
}

/// What the audio task keeps for the frames (its own: one block, PSRAM on the device).
pub struct WirePath {
    path: Option<convo::MicPath>,
    level: Option<crate::uplink::Uplink>,
    frame: [i16; 480],
    fill: usize,
    chars: [u8; CHARS],
}

impl Default for WirePath {
    fn default() -> Self {
        Self {
            path: None,
            level: None,
            frame: [0; 480],
            fill: 0,
            chars: [0; CHARS],
        }
    }
}

impl WirePath {
    /// Microphone samples at `rate` while the mode is `mode`: frames of 20 ms go to `wire`.
    pub fn feed(&mut self, wire: &MicWire, mode: u8, rate: u32, mut pcm: &[i16]) {
        if mode & NEW != 0 || self.path.as_ref().is_none_or(|p| p.rate() != rate) {
            self.path = convo::MicPath::new(rate);
            self.fill = 0;
        }
        if mode & REOPENED != 0 {
            if let Some(path) = &mut self.path {
                path.reopened();
            }
            self.fill = 0;
        }
        if mode & (NEW | REOPENED) != 0 {
            wire.seen(NEW | REOPENED);
        }
        if self.level.as_ref().is_none_or(|l| l.rate() != rate) {
            self.level = Some(crate::uplink::Uplink::new(rate));
        }
        let len = ((rate / 50) as usize).min(self.frame.len());
        while !pcm.is_empty() {
            let n = (len - self.fill).min(pcm.len());
            self.frame[self.fill..self.fill + n].copy_from_slice(&pcm[..n]);
            self.fill += n;
            pcm = &pcm[n..];
            if self.fill < len {
                break;
            }
            self.fill = 0;
            let t = tracehook::now();
            let frame = &mut self.frame[..len];
            if let Some(level) = self.level.as_mut().filter(|_| mode & LEVEL != 0) {
                level.process(frame);
                wire.note_level(level.gain_db() as i32, level.noise_floor());
            }
            match self
                .path
                .as_mut()
                .and_then(|p| p.process(frame, &mut self.chars))
            {
                Some(made) => {
                    wire.push(&made, &self.chars[..made.chars as usize]);
                    tracehook::ev(
                        tracehook::kind::MIC_PREP,
                        0,
                        len as u32,
                        u32::from(made.chars),
                        tracehook::since(t),
                    );
                }
                // (a rate the call cannot use: it is told that the capture has ended)
                None => self.ended(wire),
            }
        }
    }

    /// The capture has ended (the microphone failed).
    pub fn ended(&mut self, wire: &MicWire) {
        wire.push(&WireFrame::default(), &[]);
    }
}
