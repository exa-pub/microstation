//! `m5app`: write apps for MicroStation.
//!
//! An app is one source file:
//!
//! ```ignore
//! #![no_std]
//! #![no_main]
//! use m5app::prelude::*;
//!
//! fn main() {
//!     loop {
//!         gfx::clear(BLACK);
//!         gfx::text(10, 10, "hello", Font::Large, WHITE);
//!         gfx::frame();
//!     }
//! }
//! m5app::app!(main, name = "hello");
//! ```
//!
//! Code is plain blocking code. `gfx::frame()`, `time::sleep_ms()`, `input::wait()` and all I/O
//! calls park the app inside the host; nothing else runs it. The reference for app authors is
//! `sdk/API.md`.
#![no_std]

#[cfg(feature = "alloc")]
pub extern crate alloc;

pub mod audio;
mod fmtbuf;
pub mod fs;
pub mod gfx;
#[cfg(all(feature = "alloc", target_arch = "wasm32"))]
mod heap;
pub mod http;
pub mod input;
pub mod json;
pub mod kv;
pub mod math;
pub mod raw;
pub mod sys;
pub mod time;

pub use fmtbuf::StrBuf;

/// Error code returned by the host (a negative number).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Error(pub i32);

impl Error {
    pub const INVAL: Error = Error(-1);
    pub const NOT_FOUND: Error = Error(-2);
    pub const IO: Error = Error(-3);
    pub const LIMIT: Error = Error(-4);
    pub const BAD_HANDLE: Error = Error(-5);
    pub const UNSUPPORTED: Error = Error(-6);
    pub const TIMEOUT: Error = Error(-7);
    pub const BUSY: Error = Error(-8);
    pub const DENIED: Error = Error(-9);
    pub const EXISTS: Error = Error(-10);
    pub const NO_SPACE: Error = Error(-11);
    pub const NETWORK: Error = Error(-12);
    pub const TOO_BIG: Error = Error(-13);

    /// Short name of the code, e.g. `"NOT_FOUND"`.
    pub const fn name(self) -> &'static str {
        match self.0 {
            -1 => "INVAL",
            -2 => "NOT_FOUND",
            -3 => "IO",
            -4 => "LIMIT",
            -5 => "BAD_HANDLE",
            -6 => "UNSUPPORTED",
            -7 => "TIMEOUT",
            -8 => "BUSY",
            -9 => "DENIED",
            -10 => "EXISTS",
            -11 => "NO_SPACE",
            -12 => "NETWORK",
            -13 => "TOO_BIG",
            _ => "ERROR",
        }
    }
}

impl core::fmt::Debug for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.name())
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.name())
    }
}

/// `Result` with the host [`Error`].
pub type Result<T> = core::result::Result<T, Error>;

/// Maps a host return value: negative is an error.
#[inline]
pub(crate) fn check(v: i32) -> Result<i32> {
    if v < 0 {
        Err(Error(v))
    } else {
        Ok(v)
    }
}

/// Longest valid UTF-8 prefix of `bytes`.
pub(crate) fn utf8_prefix(bytes: &[u8]) -> &str {
    match core::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => unsafe { core::str::from_utf8_unchecked(&bytes[..e.valid_up_to()]) },
    }
}

/// Everything an app usually needs: `use m5app::prelude::*;`.
pub mod prelude {
    pub use crate::gfx::{
        rgb, Color, Font, BLACK, BLUE, CYAN, DARK_GRAY, GRAY, GREEN, MAGENTA, ORANGE, RED, WHITE,
        YELLOW,
    };
    pub use crate::input::{Event, Key};
    pub use crate::{audio, fs, gfx, http, input, json, kv, math, sys, time};
    pub use crate::{log, sfmt, Error, StrBuf};
    #[cfg(feature = "alloc")]
    pub use alloc::{boxed::Box, format, string::String, vec, vec::Vec};
    pub use core::fmt::Write;
}

/// Declares the entry point and the manifest of the app.
///
/// `m5app::app!(main, name = "clock");` or with more manifest keys:
/// `m5app::app!(main, name = "clock", fullscreen = true, version = "1.2");`
#[macro_export]
macro_rules! app {
    ($main:path) => {
        $crate::app!($main, name = "app");
    };
    ($main:path, name = $name:literal $(, $key:ident = $val:literal)* $(,)?) => {
        #[no_mangle]
        pub extern "C" fn app_main() {
            $main();
        }
        const _: () = {
            const TEXT: &str = concat!("name=", $name, "\n" $(, stringify!($key), "=", $val, "\n")*);
            #[link_section = "m5.manifest"]
            #[used]
            static MANIFEST: [u8; TEXT.len()] = {
                let mut a = [0u8; TEXT.len()];
                let b = TEXT.as_bytes();
                let mut i = 0;
                while i < b.len() {
                    a[i] = b[i];
                    i += 1;
                }
                a
            };
        };
    };
}

/// Formatted log line (info level): `log!("x = {}", x);`. Cut at 160 bytes.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {{
        let mut b = $crate::StrBuf::<160>::new();
        let _ = core::fmt::Write::write_fmt(&mut b, format_args!($($arg)*));
        $crate::sys::log(b.as_str());
    }};
}

/// Formats into a stack buffer of the given capacity and returns the [`StrBuf`] (usable as
/// `&str`): `let s = sfmt!(32, "{:02}:{:02}", h, m);`. Output beyond the capacity is cut.
#[macro_export]
macro_rules! sfmt {
    ($cap:expr, $($arg:tt)*) => {{
        let mut b = $crate::StrBuf::<{ $cap }>::new();
        let _ = core::fmt::Write::write_fmt(&mut b, format_args!($($arg)*));
        b
    }};
}

#[cfg(target_arch = "wasm32")]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    use core::fmt::Write;
    let mut b = StrBuf::<200>::new();
    match info.location() {
        Some(l) => {
            let _ = write!(b, "panic at {}:{}: {}", l.file(), l.line(), info.message());
        }
        None => {
            let _ = write!(b, "panic: {}", info.message());
        }
    }
    sys::abort(b.as_str())
}
