//! A recording the microphone "hears" (`clip`, `inject` on the bench console): uploaded into
//! [`BUF`], mixed into what the microphone driver delivers by [`mix`], which the boards' drivers
//! call. Also the bench as a loudspeaker for another board's microphone (`say`).
use alloc::vec::Vec;
use core::cell::RefCell;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use embassy_sync::blocking_mutex::{Mutex, raw::CriticalSectionRawMutex as Cs};

/// The samples, and the low byte of a sample whose high byte comes with the next line.
type Recording = (Vec<i16>, Option<u8>);
pub static BUF: Mutex<Cs, RefCell<Recording>> = Mutex::new(RefCell::new((Vec::new(), None)));

/// Where `inject` is in the recording (`usize::MAX`: not running), and its gain in percent.
pub static AT: AtomicUsize = AtomicUsize::new(usize::MAX);
/// Where it ends (a sample position; beyond the recording: at its end).
pub static END: AtomicUsize = AtomicUsize::new(usize::MAX);
pub static GAIN: AtomicUsize = AtomicUsize::new(100);
/// What is left of the room while a recording is injected, in percent (100: all of it;
/// 5: a quiet room made of the bench's fans).
pub static ROOM: AtomicUsize = AtomicUsize::new(100);

/// The microphone's sample (in the board's `tap`) at which the last injection began.
#[cfg(feature = "board-epaper-1in54-v2")]
pub static ONSET: AtomicUsize = AtomicUsize::new(usize::MAX);

/// `inject`: add the next piece of the recording to what the microphone delivers (the
/// room's own noise stays), for whoever is recording. Called by the microphone driver.
/// True when this began an injection (from the recording's start).
pub fn mix(out: &mut [i16]) -> bool {
    // (the room's share stays as it was set, also when the recording is over: `room 100`
    // or a new `inject` brings the room back)
    let room = ROOM.load(Relaxed) as i32;
    if room != 100 {
        for o in out.iter_mut() {
            *o = (*o as i32 * room / 100) as i16;
        }
    }
    let at = AT.load(Relaxed);
    if at == usize::MAX {
        return false;
    }
    let gain = GAIN.load(Relaxed) as i32;
    let left = BUF.lock(|b| {
        let pcm = &b.borrow().0;
        let end = END.load(Relaxed).min(pcm.len());
        let piece = pcm.get(at..end).unwrap_or(&[]);
        for (o, &s) in out.iter_mut().zip(piece) {
            // (gain in units of 0.1 %: speech 60 dB down is still a few LSB)
            *o = (*o as i32 + s as i32 * gain / 1000).clamp(-32768, 32767) as i16;
        }
        piece.len() > out.len()
    });
    AT.store(if left { at + out.len() } else { usize::MAX }, Relaxed);
    at == 0
}

/// Add a line of base64 (s16le); what does not fit the reserved length is dropped.
pub fn append(pcm: &mut Vec<i16>, half: &mut Option<u8>, b64: &str) {
    let (mut acc, mut bits) = (0u32, 0);
    for c in b64.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            let byte = (acc >> bits) as u8;
            match half.take() {
                None => *half = Some(byte),
                Some(lo) if pcm.len() < pcm.capacity() => {
                    pcm.push(i16::from_le_bytes([lo, byte]))
                }
                Some(_) => {}
            }
        }
    }
}
