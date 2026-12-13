//! # sonic — encrypted acoustic transfer of a WiFi password
//!
//! The device shows a QR code with an ephemeral X25519 public key, a phone
//! opens a static web page, the user types the WiFi password and the page
//! plays a short sound that the device's microphone picks up. This crate
//! contains everything both sides need:
//!
//! * [`crypto`] — X25519 + HKDF-SHA256 + ChaCha20-Poly1305 sealing of the password,
//! * [`url`] — the QR URL builder (device) and parser (page),
//! * [`modem`] — the two audio modems' common ground: [`Modem`], [`modem::Modulator`]
//!   (bytes → PCM, either modem) and the streaming [`modem::Receiver`] (16 kHz PCM → bytes,
//!   both modems at once),
//! * [`chime`] — the default modem, a pentatonic chime,
//! * [`classic`] — the fallback modem (multi-tone, harsher, more robust; the only one of
//!   firmware before the chime),
//! * [`rs`] — the Reed-Solomon codes used by the modems,
//! * [`DeviceSession`] — the one-stop device-side API (key + URL + receiver + decrypt),
//! * [`encode_for_url`] — the one-stop page-side API (URL + password → frame).
//!
//! The crate is `no_std` (it needs `alloc` for a handful of buffers that are
//! allocated once when a [`modem::Receiver`] is created, ~60 KB in total).
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]
// DSP loops index several parallel arrays; iterator chains would obscure them.
#![allow(clippy::needless_range_loop)]

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

pub mod chime;
pub mod classic;
pub mod crypto;
pub mod modem;
pub mod rs;
mod session;
#[cfg(feature = "sim")]
pub mod sim;
pub mod url;

pub use crypto::{CryptoError, DeviceKey, Password};
pub use modem::{Modem, Modulator, Receiver, RxPhase, RxStatus};
pub use rand_core;
pub use session::{encode_for_url, DeviceSession, EncodeError};
pub use url::{Invite, DEFAULT_BASE_URL, PROTOCOL_VERSION};

/// Longest payload the modem can carry in one frame.
pub const MAX_FRAME: usize = 127;

/// A small fixed-capacity byte buffer holding one modem frame.
#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    len: u8,
    data: [u8; MAX_FRAME],
}

impl Frame {
    /// An empty frame.
    pub const fn new() -> Self {
        Self { len: 0, data: [0; MAX_FRAME] }
    }
    /// Copy `bytes` into a frame; `None` if longer than [`MAX_FRAME`].
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_FRAME {
            return None;
        }
        let mut f = Self::new();
        f.extend(bytes);
        Some(f)
    }
    /// Append bytes (panics on overflow).
    pub(crate) fn extend(&mut self, bytes: &[u8]) {
        let l = self.len as usize;
        self.data[l..l + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len() as u8;
    }
    /// The frame contents.
    pub fn as_bytes(&self) -> &[u8] {
        &self.data[..self.len as usize]
    }
    /// Length in bytes.
    pub fn len(&self) -> usize {
        self.len as usize
    }
    /// True if the frame holds no bytes.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Default for Frame {
    fn default() -> Self {
        Self::new()
    }
}

impl core::ops::Deref for Frame {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl core::fmt::Debug for Frame {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Frame({} bytes)", self.len)
    }
}
