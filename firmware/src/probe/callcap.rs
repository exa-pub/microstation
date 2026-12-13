//! A call's capture for the host replay bench (`callcap` on the bench console,
//! `tools/callreplay`): the microphone as captured and the speaker's signal at the same moments
//! (the reference), and the call's events, on one clock.
//!
//! The file it dumps (`#C` lines; `tools/hw/ws.py capture` writes it out) is the format
//! `tools/callreplay` reads (`capture.rs` there):
//!
//! * a header of 32 bytes: `MSCALL01`, the microphone's and the speaker's rate (u32 each), the
//!   call's duplex class (0 half, 1 full without echo control, 2 full), the coupling in dB the
//!   call's turn manager starts from (i8, -128: none), flags (bit 0: the uplink's level
//!   control), the call's audio frame (ms, u16);
//! * records of 20 bytes, little-endian: microseconds since the capture was armed (u32), kind
//!   (u8), core (u8), x (u16), a, b, c (u32 each). The kinds are `tracehook::kind`'s (the
//!   server's events, the playout, the turn record, mute) and three of this file: a block of
//!   the microphone ([`AUDIO`], x pairs of microphone and reference samples, i16 each, follow
//!   the record), the microphone stream opened ([`MIC_OPEN`]) and a known start of the
//!   caller's speech ([`ONSET`]: the bench's `inject`, at the next block).
//!
//! Only in bring-up builds (the `probe` module); disarmed, a hook costs a load. Only the
//! Waveshare board's driver records audio (`epaper_1in54_v2::audio`): on the Core2 the audio
//! hooks are unused.
#![cfg_attr(not(feature = "board-epaper-1in54-v2"), allow(dead_code))]
use alloc::vec::Vec;
use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

use embassy_sync::blocking_mutex::{raw::CriticalSectionRawMutex, Mutex};

pub const AUDIO: u8 = 0xA0;
pub const MIC_OPEN: u8 = 0xA1;
pub const ONSET: u8 = 0xA2;

const HEADER: usize = 32;
const REC: usize = 20;

static BUF: Mutex<CriticalSectionRawMutex, RefCell<Option<Vec<u8>>>> =
    Mutex::new(RefCell::new(None));
static ARMED: AtomicBool = AtomicBool::new(false);
/// esp-hal's clock (low 32 bits of the microseconds) when the capture was armed.
static T0: AtomicU32 = AtomicU32::new(0);

fn clock() -> u32 {
    esp_hal::time::Instant::now()
        .duration_since_epoch()
        .as_micros() as u32
}

/// What the replay needs to know of the call besides what is recorded.
pub struct Call {
    pub mic_rate: u32,
    pub speaker_rate: u32,
    /// 0 half, 1 full without echo control, 2 full.
    pub duplex: u8,
    pub coupling_db: Option<i8>,
    pub uplink_level: bool,
    pub frame_ms: u16,
}

/// Start a capture of at most `bytes` (PSRAM). False: no memory.
pub fn arm(bytes: usize, call: &Call) -> bool {
    ARMED.store(false, Relaxed);
    BUF.lock(|b| *b.borrow_mut() = None);
    let mut v = Vec::new();
    if v.try_reserve_exact(bytes.max(HEADER)).is_err() {
        return false;
    }
    let mut h = [0u8; HEADER];
    h[..8].copy_from_slice(b"MSCALL01");
    h[8..12].copy_from_slice(&call.mic_rate.to_le_bytes());
    h[12..16].copy_from_slice(&call.speaker_rate.to_le_bytes());
    h[16] = call.duplex;
    h[17] = call.coupling_db.unwrap_or(i8::MIN) as u8;
    h[18] = u8::from(call.uplink_level);
    h[20..22].copy_from_slice(&call.frame_ms.to_le_bytes());
    v.extend_from_slice(&h);
    BUF.lock(|b| *b.borrow_mut() = Some(v));
    T0.store(clock(), Relaxed);
    ARMED.store(true, Relaxed);
    true
}

/// Stop recording; returns the bytes recorded.
pub fn stop() -> usize {
    ARMED.store(false, Relaxed);
    BUF.lock(|b| b.borrow().as_ref().map_or(0, |v| v.len()))
}

/// Takes the capture (empty if there is none).
pub fn take() -> Vec<u8> {
    ARMED.store(false, Relaxed);
    BUF.lock(|b| b.borrow_mut().take()).unwrap_or_default()
}

fn put(kind: u8, x: u16, a: u32, b: u32, c: u32, pairs: Option<(&[i16], &[i16])>) {
    if !ARMED.load(Relaxed) {
        return;
    }
    let t = clock().wrapping_sub(T0.load(Relaxed));
    let core = esp_hal::system::Cpu::current() as u8;
    BUF.lock(|buf| {
        let mut buf = buf.borrow_mut();
        let Some(v) = buf.as_mut() else { return };
        let extra = pairs.map_or(0, |(m, _)| m.len() * 4);
        if v.len() + REC + extra > v.capacity() {
            // full: the capture ends here
            ARMED.store(false, Relaxed);
            return;
        }
        let mut r = [0u8; REC];
        r[0..4].copy_from_slice(&t.to_le_bytes());
        r[4] = kind;
        r[5] = core;
        r[6..8].copy_from_slice(&x.to_le_bytes());
        r[8..12].copy_from_slice(&a.to_le_bytes());
        r[12..16].copy_from_slice(&b.to_le_bytes());
        r[16..20].copy_from_slice(&c.to_le_bytes());
        v.extend_from_slice(&r);
        if let Some((mic, reference)) = pairs {
            for (k, m) in mic.iter().enumerate() {
                v.extend_from_slice(&m.to_le_bytes());
                v.extend_from_slice(&reference.get(k).copied().unwrap_or(0).to_le_bytes());
            }
        }
    });
}

/// The microphone driver: a block as captured, and the reference at the same moments.
pub fn audio(mic: &[i16], reference: Option<&[i16]>) {
    let n = mic.len().min(u16::MAX as usize);
    put(
        AUDIO,
        n as u16,
        0,
        0,
        0,
        Some((&mic[..n], reference.unwrap_or(&[]))),
    );
}

/// The microphone driver: a stream was opened at `rate`.
pub fn mic_open(rate: u32) {
    put(MIC_OPEN, 0, rate, 0, 0, None);
}

/// The bench: the caller's speech starts with the next block.
pub fn onset() {
    put(ONSET, 0, 0, 0, 0, None);
}

/// The trace points (`tracehook::ev`) the replay needs: the call's events.
pub fn event(kind: u8, x: u16, a: u32, b: u32, c: u32) {
    use tracehook::kind::{EVENT, MUTE, PLAY_POP, TURN};
    if matches!(kind, EVENT | PLAY_POP | TURN | MUTE) {
        put(kind, x, a, b, c, None);
    }
}
