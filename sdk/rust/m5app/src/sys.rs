//! System: logging, exit, launch arguments, board capabilities, power.

use crate::{check, raw, utf8_prefix, Result};

/// Writes a line to the app log (visible to the bot). See also the `log!` macro.
pub fn log(msg: &str) {
    unsafe { raw::log(2, msg.as_ptr(), msg.len()) }
}

/// Logs with a level: 0 error, 1 warning, 2 info, 3 debug.
pub fn log_level(level: i32, msg: &str) {
    unsafe { raw::log(level, msg.as_ptr(), msg.len()) }
}

/// Ends the app with an exit code (0 = success).
pub fn exit(code: i32) -> ! {
    unsafe { raw::exit(code) }
}

/// Ends the app with an error message.
pub fn abort(msg: &str) -> ! {
    unsafe { raw::abort(msg.as_ptr(), msg.len()) }
}

/// The argument string the app was started with (`""` if none).
pub fn arg(buf: &mut [u8]) -> &str {
    let n = unsafe { raw::arg(buf.as_mut_ptr(), buf.len()) }.max(0) as usize;
    utf8_prefix(&buf[..n.min(buf.len())])
}

/// Ends this app and asks the system to start another one. Returns only on error.
pub fn launch(app: &str, arg: &str) -> Result<()> {
    check(unsafe { raw::launch(app.as_ptr(), app.len(), arg.as_ptr(), arg.len()) }).map(|_| ())
}

/// 32 random bits.
pub fn random() -> u32 {
    unsafe { raw::random() as u32 }
}

/// Random number in `0..n` (0 if `n` is 0).
pub fn random_below(n: u32) -> u32 {
    if n == 0 {
        0
    } else {
        ((random() as u64 * n as u64) >> 32) as u32
    }
}

/// Battery `(percent, charging)`, if the board has a gauge.
pub fn battery() -> Option<(u32, bool)> {
    let v = unsafe { raw::battery() };
    if v < 0 {
        None
    } else {
        Some(((v & 0xff) as u32, v & 0x100 != 0))
    }
}

/// Sets the backlight, 0..100 percent.
pub fn backlight(percent: u32) {
    unsafe {
        raw::backlight(percent as i32);
    }
}

/// Runs the vibration motor.
pub fn vibrate(ms: u32) {
    unsafe {
        raw::vibrate(ms as i32);
    }
}

/// API minor version of the host.
pub fn api_version() -> i32 {
    unsafe { raw::api_version() }
}

/// What the board offers. Apps must adapt to it instead of assuming a Core2.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Caps {
    /// Has hardware keys (see `keys_mask`).
    pub keys: bool,
    pub speaker: bool,
    pub mic: bool,
    pub full_duplex: bool,
    pub sd_card: bool,
    pub battery: bool,
    pub vibration: bool,
    pub rtc: bool,
    pub imu: bool,
    /// Has a touch screen. Without it only key events arrive.
    pub touch: bool,
    /// Black/white display: colours are thresholded; draw with BLACK and WHITE.
    pub mono: bool,
    /// Slow display (e-paper): `gfx::frame()` takes 0.3..2 s; redraw only when content changes.
    pub slow: bool,
    /// Bitmask of the keys that exist: 1 A, 2 B, 4 C.
    pub keys_mask: u32,
    /// Typical milliseconds between frames.
    pub frame_ms: u32,
}

pub fn caps() -> Caps {
    let b = unsafe { raw::caps() };
    let bit = |n: i32| b & (1 << n) != 0;
    Caps {
        keys: bit(0),
        speaker: bit(1),
        mic: bit(2),
        full_duplex: bit(3),
        sd_card: bit(4),
        battery: bit(5),
        vibration: bit(6),
        rtc: bit(7),
        imu: bit(8),
        touch: bit(9),
        mono: bit(10),
        slow: bit(11),
        keys_mask: unsafe { raw::info(4) }.max(0) as u32,
        frame_ms: unsafe { raw::info(5) }.max(0) as u32,
    }
}

/// Board name, e.g. `"core2-v13"`.
pub fn board(buf: &mut [u8]) -> &str {
    let n = unsafe { raw::board(buf.as_mut_ptr(), buf.len()) }.max(0) as usize;
    utf8_prefix(&buf[..n.min(buf.len())])
}
