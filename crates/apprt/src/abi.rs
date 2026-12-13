//! Constants and fixed layouts of the `m5_v1` guest ABI.
//!
//! Everything here is part of the published contract (see `sdk/API.md`): changing a value breaks
//! already-built apps.

use core::fmt;

/// Wasm import module name. The major version is part of the name.
pub const MODULE: &str = "m5_v1";
/// Minor API version returned by `api_version()`; bumped when functions are added.
pub const API_VERSION: i32 = 1;
/// Name of the exported entry point `() -> ()`.
pub const ENTRY: &str = "app_main";
/// Name of the custom section holding the manifest (`key=value` lines).
pub const MANIFEST_SECTION: &str = "m5.manifest";
/// Module/field of an imported linear memory (apps linked with `--import-memory`).
pub const MEMORY_IMPORT: (&str, &str) = ("env", "memory");

/// Error codes returned to the guest as negative `i32` values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Errno {
    /// Invalid argument (bad enum value, malformed UTF-8, bad path, ...).
    Inval = -1,
    /// File, key, header or JSON path not found.
    NotFound = -2,
    /// I/O error.
    Io = -3,
    /// A per-app limit or quota was exceeded.
    Limit = -4,
    /// Unknown or closed handle.
    BadHandle = -5,
    /// The host does not provide this feature.
    Unsupported = -6,
    /// Timed out.
    Timeout = -7,
    /// Resource busy (e.g. microphone in use).
    Busy = -8,
    /// Permission denied (outside the app root, network not allowed, ...).
    Denied = -9,
    /// Already exists.
    Exists = -10,
    /// No space left.
    NoSpace = -11,
    /// Network failure (DNS, connect, TLS, reset).
    Network = -12,
    /// Data too large for the provided buffer or protocol.
    TooBig = -13,
}

impl Errno {
    /// The raw (negative) code.
    pub const fn code(self) -> i32 {
        self as i32
    }

    /// All codes with their SDK constant names (used by the generators and docs).
    pub const ALL: &'static [(Errno, &'static str, &'static str)] = &[
        (Errno::Inval, "INVAL", "invalid argument"),
        (Errno::NotFound, "NOT_FOUND", "not found"),
        (Errno::Io, "IO", "I/O error"),
        (Errno::Limit, "LIMIT", "limit or quota exceeded"),
        (Errno::BadHandle, "BAD_HANDLE", "bad handle"),
        (Errno::Unsupported, "UNSUPPORTED", "not supported"),
        (Errno::Timeout, "TIMEOUT", "timed out"),
        (Errno::Busy, "BUSY", "busy"),
        (Errno::Denied, "DENIED", "permission denied"),
        (Errno::Exists, "EXISTS", "already exists"),
        (Errno::NoSpace, "NO_SPACE", "no space left"),
        (Errno::Network, "NETWORK", "network error"),
        (Errno::TooBig, "TOO_BIG", "too big"),
    ];
}

impl fmt::Display for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = Errno::ALL
            .iter()
            .find(|(e, _, _)| e == self)
            .map_or("error", |(_, _, t)| t);
        f.write_str(text)
    }
}

/// Built-in fonts. Every font covers ASCII and Cyrillic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Font {
    /// About 10 px high.
    Small = 0,
    /// About 15 px high.
    Medium = 1,
    /// About 20 px high.
    Large = 2,
    /// About 40 px high (clock digits, headlines).
    Huge = 3,
}

impl Font {
    /// Decodes the ABI value; unknown values fall back to [`Font::Medium`].
    pub const fn from_abi(v: i32) -> Font {
        match v {
            0 => Font::Small,
            2 => Font::Large,
            3 => Font::Huge,
            _ => Font::Medium,
        }
    }
}

/// Log levels of `log(level, ..)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LogLevel {
    Error = 0,
    Warn = 1,
    Info = 2,
    Debug = 3,
}

impl LogLevel {
    pub const fn from_abi(v: i32) -> LogLevel {
        match v {
            0 => LogLevel::Error,
            1 => LogLevel::Warn,
            3 => LogLevel::Debug,
            _ => LogLevel::Info,
        }
    }
}

/// The three touch keys below the Core2 screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Key {
    A = 0,
    B = 1,
    C = 2,
}

/// An input event. ABI layout (8 bytes, little endian):
/// `kind: u8, key: u8, x: i16, y: i16, reserved: u16`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    TouchDown { x: i16, y: i16 },
    TouchMove { x: i16, y: i16 },
    TouchUp { x: i16, y: i16 },
    KeyDown(Key),
    KeyUp(Key),
}

/// `Event` kind values.
pub const EV_TOUCH_DOWN: u8 = 1;
pub const EV_TOUCH_MOVE: u8 = 2;
pub const EV_TOUCH_UP: u8 = 3;
pub const EV_KEY_DOWN: u8 = 4;
pub const EV_KEY_UP: u8 = 5;
/// Size of the `Event` struct in guest memory.
pub const EVENT_SIZE: usize = 8;

impl Event {
    /// Encodes the event in its ABI layout.
    pub fn to_abi(self) -> [u8; EVENT_SIZE] {
        let (kind, key, x, y) = match self {
            Event::TouchDown { x, y } => (EV_TOUCH_DOWN, 0, x, y),
            Event::TouchMove { x, y } => (EV_TOUCH_MOVE, 0, x, y),
            Event::TouchUp { x, y } => (EV_TOUCH_UP, 0, x, y),
            Event::KeyDown(k) => (EV_KEY_DOWN, k as u8, 0, 0),
            Event::KeyUp(k) => (EV_KEY_UP, k as u8, 0, 0),
        };
        let mut b = [0u8; EVENT_SIZE];
        b[0] = kind;
        b[1] = key;
        b[2..4].copy_from_slice(&x.to_le_bytes());
        b[4..6].copy_from_slice(&y.to_le_bytes());
        b
    }
}

/// Size of the `Point` struct (`x: i16, y: i16`) written by `touch()`.
pub const POINT_SIZE: usize = 4;
/// Size of the `DateTime` struct written by `local_time()`:
/// `year: i16, month: u8, day: u8, hour: u8, minute: u8, second: u8, weekday: u8 (0 = Sunday),
/// utc_offset_min: i16, tz_known: u16`.
pub const DATETIME_SIZE: usize = 12;
/// Size of the `Stat` struct written by `fs_stat()`: `size: u32, kind: u32 (1 file, 2 dir)`.
pub const STAT_SIZE: usize = 8;

/// `fs_open` flags.
pub mod open {
    pub const READ: i32 = 1;
    pub const WRITE: i32 = 2;
    pub const CREATE: i32 = 4;
    pub const TRUNCATE: i32 = 8;
    pub const APPEND: i32 = 16;
    pub const ALL: i32 = 31;
}

/// Decoded `fs_open` flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct OpenFlags {
    pub read: bool,
    pub write: bool,
    pub create: bool,
    pub truncate: bool,
    pub append: bool,
}

impl OpenFlags {
    pub fn from_abi(v: i32) -> Option<OpenFlags> {
        if v & !open::ALL != 0 || v & (open::READ | open::WRITE | open::APPEND) == 0 {
            return None;
        }
        Some(OpenFlags {
            read: v & open::READ != 0,
            write: v & (open::WRITE | open::APPEND) != 0,
            create: v & open::CREATE != 0,
            truncate: v & open::TRUNCATE != 0,
            append: v & open::APPEND != 0,
        })
    }
}

/// `fs_seek` origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeekFrom {
    Start(u64),
    Current(i64),
    End(i64),
}

/// File kind reported by `fs_stat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    pub size: u32,
    pub is_dir: bool,
}

/// HTTP methods of `http_request` (ABI values 0..=5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Method {
    Get = 0,
    Post = 1,
    Put = 2,
    Delete = 3,
    Head = 4,
    Patch = 5,
}

impl Method {
    pub const fn from_abi(v: i32) -> Option<Method> {
        Some(match v {
            0 => Method::Get,
            1 => Method::Post,
            2 => Method::Put,
            3 => Method::Delete,
            4 => Method::Head,
            5 => Method::Patch,
            _ => return None,
        })
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
            Method::Head => "HEAD",
            Method::Patch => "PATCH",
        }
    }
}

/// `keys()` bitmask values.
pub const KEY_A_MASK: i32 = 1;
pub const KEY_B_MASK: i32 = 2;
pub const KEY_C_MASK: i32 = 4;

/// `battery()` flag added to the percentage while charging.
pub const BATTERY_CHARGING: i32 = 0x100;
