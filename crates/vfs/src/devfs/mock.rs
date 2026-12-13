//! `MockNodes`: a deterministic [`DeviceNodes`] implementation without any
//! hardware, for test suites and for a host simulator.
//!
//! - Screen: a generated test pattern of configurable size that looks like
//!   a user interface (title bar, buttons, glyph-like dots, a gradient), or
//!   caller-supplied pixels.
//! - Microphone: a sine tone.
//! - Speaker: records what was played (rate and samples) for inspection.
//! - Touch/keys: logged. Backlight: a value. Random: a seeded xorshift.
//! - `/proc`: canned texts that can be replaced.
//!
//! With [`MockNodes::set_yielding`] every async method suspends once before
//! it does its work, which lets tests cancel a task in the middle of a call.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use async_trait::async_trait;

use super::{DeviceNodes, InputEvent, DEFAULT_PROC_NODES};
use crate::{Error, Result};

/// How a playback on the mock speaker ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayState {
    Playing,
    Finished,
    Aborted,
}

/// One playback recorded by the mock speaker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playback {
    pub rate: u32,
    pub samples: Vec<i16>,
    pub state: PlayState,
}

/// Sine of `phase` (a full turn is 2^32), scaled to `amplitude`. Integer
/// only (Bhaskara's approximation, within 0.2 % of full scale).
pub fn sine(phase: u32, amplitude: i16) -> i16 {
    const N: i64 = 1 << 15;
    // Position inside the half wave, 0..N.
    let x = ((phase & 0x7FFF_FFFF) >> 16) as i64;
    let q = x * (N - x);
    let v = (amplitude as i64 * 16 * q) / (5 * N * N - 4 * q);
    if phase & 0x8000_0000 != 0 {
        -v as i16
    } else {
        v as i16
    }
}

/// Pixel of the built-in test pattern for a screen of `w` x `h`.
pub fn test_pattern(x: u16, y: u16, w: u16, h: u16) -> u16 {
    const BACKGROUND: u16 = 0x18E3;
    const TITLE: u16 = 0x0339;
    const TEXT: u16 = 0xFFFF;
    const BUTTONS: [u16; 3] = [0xF800, 0x07E0, 0x001F];
    let (x32, y32, w32, h32) = (x as u32, y as u32, (w as u32).max(1), (h as u32).max(1));
    let title_h = h32 / 10;
    let band_y = h32 - h32 / 8;
    if y32 < title_h {
        // Title bar with a row of glyph-like dots.
        let glyph_row = y32 >= title_h / 3 && y32 < title_h * 2 / 3;
        if glyph_row && x32 > 4 && x32 < w32 / 2 && (x32 * 7 + y32 * 3) % 5 < 2 {
            TEXT
        } else {
            TITLE
        }
    } else if y32 >= band_y {
        // Horizontal gradient band at the bottom.
        let level = (x32 * 31 / w32) as u16;
        (level << 11) | ((level * 2) << 5) | level
    } else {
        // Three buttons on a flat background.
        let bw = w32 / 4;
        let top = h32 / 3;
        let bottom = h32 / 2;
        if y32 >= top && y32 < bottom && bw > 0 {
            for (i, colour) in BUTTONS.iter().enumerate() {
                let left = bw / 4 + i as u32 * (bw + bw / 4);
                if x32 >= left && x32 < left + bw {
                    let border = x32 == left || x32 == left + bw - 1 || y32 == top;
                    return if border || y32 == bottom - 1 {
                        TEXT
                    } else {
                        *colour
                    };
                }
            }
        }
        BACKGROUND
    }
}

/// Deterministic stand-in for the station hardware. See the module docs.
pub struct MockNodes {
    size: (u16, u16),
    pixels: RefCell<Option<Vec<u16>>>,
    freezes: Cell<i32>,
    mic_rate: Cell<u32>,
    mic_freq: Cell<u32>,
    mic_phase: Cell<u32>,
    mic_active: Cell<bool>,
    mic_starts: Cell<u32>,
    /// Samples the microphone still delivers before it "ends early".
    mic_budget: Cell<Option<u32>>,
    plays: RefCell<Vec<Playback>>,
    speaker_active: Cell<bool>,
    speaker_max_rate: Cell<u32>,
    inputs: RefCell<Vec<InputEvent>>,
    backlight: Cell<u8>,
    rng: Cell<u32>,
    procs: RefCell<Vec<(String, String)>>,
    proc_nodes: Cell<&'static [&'static str]>,
    yielding: Cell<bool>,
}

impl Default for MockNodes {
    fn default() -> Self {
        MockNodes::new()
    }
}

impl MockNodes {
    /// Amplitude of the microphone tone.
    pub const MIC_AMPLITUDE: i16 = 8000;

    /// A 320x240 station.
    pub fn new() -> MockNodes {
        MockNodes::with_screen(320, 240)
    }

    /// A station with a screen of the given size showing [`test_pattern`].
    pub fn with_screen(width: u16, height: u16) -> MockNodes {
        let canned = [
            (
                "meminfo",
                "heap_internal_total: 180000\nheap_internal_free: 52000\nheap_psram_total: 4194304\nheap_psram_free: 3145728\n",
            ),
            ("uptime", "123.45\n"),
            ("wifi", "state: connected\nssid: mocknet\nrssi: -55\nip: 192.0.2.10\n"),
            ("apps", "clock\trunning\nnotes\tstopped\n"),
            ("version", "station-mock 0.0.0\n"),
            ("battery", "percent: 87\ncharging: no\nvoltage_mv: 4012\n"),
        ];
        MockNodes {
            size: (width, height),
            pixels: RefCell::new(None),
            freezes: Cell::new(0),
            mic_rate: Cell::new(16_000),
            mic_freq: Cell::new(440),
            mic_phase: Cell::new(0),
            mic_active: Cell::new(false),
            mic_starts: Cell::new(0),
            mic_budget: Cell::new(None),
            plays: RefCell::new(Vec::new()),
            speaker_active: Cell::new(false),
            speaker_max_rate: Cell::new(u32::MAX),
            inputs: RefCell::new(Vec::new()),
            backlight: Cell::new(80),
            rng: Cell::new(0x1234_5678),
            procs: RefCell::new(
                canned
                    .iter()
                    .map(|(k, v)| (String::from(*k), String::from(*v)))
                    .collect(),
            ),
            proc_nodes: Cell::new(&DEFAULT_PROC_NODES),
            yielding: Cell::new(false),
        }
    }

    /// Replace the screen content. `pixels` must hold `width * height`
    /// RGB565 values, row by row; anything else restores the test pattern.
    pub fn set_screen(&self, pixels: Vec<u16>) {
        let expected = self.size.0 as usize * self.size.1 as usize;
        *self.pixels.borrow_mut() = if pixels.len() == expected {
            Some(pixels)
        } else {
            None
        };
    }

    /// The pixel currently shown at `(x, y)`.
    pub fn pixel(&self, x: u16, y: u16) -> u16 {
        match &*self.pixels.borrow() {
            Some(p) => p[y as usize * self.size.0 as usize + x as usize],
            None => test_pattern(x, y, self.size.0, self.size.1),
        }
    }

    /// `screen_freeze` calls minus `screen_thaw` calls (0 when no screen
    /// node is open).
    pub fn screen_holds(&self) -> i32 {
        self.freezes.get()
    }

    /// Sample rate and tone frequency of the microphone (default 16 kHz, 440 Hz).
    pub fn set_mic(&self, rate: u32, freq: u32) {
        self.mic_rate.set(rate);
        self.mic_freq.set(freq);
    }

    /// Let the microphone end after `samples` more samples (`None`: never).
    pub fn set_mic_budget(&self, samples: Option<u32>) {
        self.mic_budget.set(samples);
    }

    pub fn mic_active(&self) -> bool {
        self.mic_active.get()
    }

    /// Number of successful `mic_start` calls so far.
    pub fn mic_starts(&self) -> u32 {
        self.mic_starts.get()
    }

    /// The `n`-th sample of a recording.
    pub fn mic_sample(&self, n: u32) -> i16 {
        sine(n.wrapping_mul(self.mic_step()), Self::MIC_AMPLITUDE)
    }

    fn mic_step(&self) -> u32 {
        let rate = self.mic_rate.get().max(1) as u64;
        (((self.mic_freq.get() as u64) << 32) / rate) as u32
    }

    /// Reject playback above this sample rate with `Unsupported`.
    pub fn set_speaker_max_rate(&self, rate: u32) {
        self.speaker_max_rate.set(rate);
    }

    pub fn speaker_active(&self) -> bool {
        self.speaker_active.get()
    }

    /// Everything played so far, oldest first.
    pub fn playbacks(&self) -> Vec<Playback> {
        self.plays.borrow().clone()
    }

    /// Forget the recorded playbacks.
    pub fn clear_playbacks(&self) {
        self.plays.borrow_mut().clear();
    }

    /// The injected input events so far, oldest first.
    pub fn inputs(&self) -> Vec<InputEvent> {
        self.inputs.borrow().clone()
    }

    pub fn clear_inputs(&self) {
        self.inputs.borrow_mut().clear();
    }

    pub fn backlight_value(&self) -> u8 {
        self.backlight.get()
    }

    /// Restart the random generator.
    pub fn seed(&self, seed: u32) {
        self.rng.set(seed | 1);
    }

    /// Set the text of a `/proc` file.
    pub fn set_proc(&self, name: &str, text: &str) {
        let mut procs = self.procs.borrow_mut();
        match procs.iter_mut().find(|(k, _)| k == name) {
            Some(entry) => entry.1 = String::from(text),
            None => procs.push((String::from(name), String::from(text))),
        }
    }

    /// Replace the list of `/proc` files.
    pub fn set_proc_nodes(&self, names: &'static [&'static str]) {
        self.proc_nodes.set(names);
    }

    /// Make every async method suspend once before doing its work.
    pub fn set_yielding(&self, on: bool) {
        self.yielding.set(on);
    }

    async fn pause(&self) {
        if self.yielding.get() {
            embassy_futures::yield_now().await;
        }
    }
}

#[async_trait(?Send)]
impl DeviceNodes for MockNodes {
    fn screen_size(&self) -> (u16, u16) {
        self.size
    }

    fn screen_read(&self, x: u16, y: u16, out: &mut [u16]) {
        match &*self.pixels.borrow() {
            Some(p) => {
                let start = y as usize * self.size.0 as usize + x as usize;
                out.copy_from_slice(&p[start..start + out.len()]);
            }
            None => {
                for (i, px) in out.iter_mut().enumerate() {
                    *px = test_pattern(x + i as u16, y, self.size.0, self.size.1);
                }
            }
        }
    }

    fn screen_freeze(&self) {
        self.freezes.set(self.freezes.get() + 1);
    }

    fn screen_thaw(&self) {
        self.freezes.set(self.freezes.get() - 1);
    }

    fn mic_start(&self) -> Result<u32> {
        if self.mic_active.get() || self.speaker_active.get() {
            return Err(Error::Busy);
        }
        self.mic_active.set(true);
        self.mic_starts.set(self.mic_starts.get() + 1);
        self.mic_phase.set(0);
        Ok(self.mic_rate.get())
    }

    async fn mic_read(&self, out: &mut [i16]) -> Result<usize> {
        self.pause().await;
        if !self.mic_active.get() {
            return Err(Error::Io);
        }
        let mut n = out.len();
        if let Some(budget) = self.mic_budget.get() {
            n = n.min(budget as usize);
            self.mic_budget.set(Some(budget - n as u32));
        }
        let step = self.mic_step();
        let mut phase = self.mic_phase.get();
        for s in &mut out[..n] {
            *s = sine(phase, Self::MIC_AMPLITUDE);
            phase = phase.wrapping_add(step);
        }
        self.mic_phase.set(phase);
        Ok(n)
    }

    fn mic_stop(&self) {
        self.mic_active.set(false);
    }

    fn speaker_start(&self, rate: u32) -> Result<()> {
        if self.speaker_active.get() || self.mic_active.get() {
            return Err(Error::Busy);
        }
        if rate > self.speaker_max_rate.get() {
            return Err(Error::Unsupported);
        }
        self.speaker_active.set(true);
        self.plays.borrow_mut().push(Playback {
            rate,
            samples: Vec::new(),
            state: PlayState::Playing,
        });
        Ok(())
    }

    async fn speaker_write(&self, samples: &[i16]) -> Result<()> {
        self.pause().await;
        if !self.speaker_active.get() {
            return Err(Error::Io);
        }
        if let Some(p) = self.plays.borrow_mut().last_mut() {
            p.samples.extend_from_slice(samples);
        }
        Ok(())
    }

    async fn speaker_finish(&self) -> Result<()> {
        self.pause().await;
        if self.speaker_active.replace(false) {
            if let Some(p) = self.plays.borrow_mut().last_mut() {
                p.state = PlayState::Finished;
            }
        }
        Ok(())
    }

    fn speaker_abort(&self) {
        if self.speaker_active.replace(false) {
            if let Some(p) = self.plays.borrow_mut().last_mut() {
                p.state = PlayState::Aborted;
            }
        }
    }

    async fn input(&self, event: InputEvent) -> Result<()> {
        self.pause().await;
        self.inputs.borrow_mut().push(event);
        Ok(())
    }

    fn backlight(&self) -> Result<u8> {
        Ok(self.backlight.get())
    }

    async fn set_backlight(&self, percent: u8) -> Result<()> {
        self.pause().await;
        self.backlight.set(percent);
        Ok(())
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<()> {
        let mut s = self.rng.get();
        for b in buf {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            *b = (s >> 24) as u8;
        }
        self.rng.set(s);
        Ok(())
    }

    fn proc_nodes(&self) -> &[&'static str] {
        self.proc_nodes.get()
    }

    fn proc_read(&self, name: &str, out: &mut String) -> bool {
        match self.procs.borrow().iter().find(|(k, _)| k == name) {
            Some((_, text)) => {
                out.push_str(text);
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sine_shape() {
        assert_eq!(sine(0, 1000), 0);
        assert_eq!(sine(1 << 30, 1000), 1000);
        assert_eq!(sine(3 << 30, 1000), -1000);
        assert_eq!(sine(1 << 31, 1000), 0);
        // 30 degrees: 0.5 within the approximation error.
        let v = sine((1u64 << 32).div_ceil(12) as u32, 10000);
        assert!((4980..=5020).contains(&v), "{v}");
        let v = sine(((7u64 << 32) / 12) as u32, 10000);
        assert!((-5020..=-4980).contains(&v), "{v}");
    }

    #[test]
    fn pattern_is_stable_for_odd_sizes() {
        for (w, h) in [(1u16, 1u16), (2, 3), (7, 5), (320, 240), (33, 17)] {
            for y in 0..h {
                for x in 0..w {
                    let _ = test_pattern(x, y, w, h);
                }
            }
        }
        let m = MockNodes::with_screen(4, 2);
        m.set_screen((0..8).collect());
        assert_eq!(m.pixel(3, 1), 7);
        let mut row = [0u16; 2];
        m.screen_read(1, 1, &mut row);
        assert_eq!(row, [5, 6]);
        m.set_screen(alloc::vec![1, 2, 3]);
        assert_eq!(m.pixel(0, 0), test_pattern(0, 0, 4, 2));
    }
}
