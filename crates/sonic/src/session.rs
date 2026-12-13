//! High-level glue: what the firmware and the web page actually call.

use alloc::string::String;
use core::fmt::Write;

use rand_core::CryptoRng;

use crate::crypto::{self, CryptoError, DeviceKey, Password, FRAME_LENS, MAX_SSID_LEN};
use crate::modem::{Receiver, RxStatus};
use crate::url::{self, UrlError};
use crate::Frame;

/// Device side of one WiFi-password transfer: an ephemeral key pair, the QR
/// URL and a receiver that listens for both sounds (the chime and the classic one).
///
/// ```ignore
/// let mut session = DeviceSession::new(&mut rng, b"HomeNet")?;
/// show_qr(&session.url(sonic::DEFAULT_BASE_URL));
/// loop {
///     let pcm: &[i16] = mic.read();            // 16 kHz mono
///     if let Some(password) = session.push(pcm) {
///         break password;                       // drop the session afterwards
///     }
///     draw_meter(session.status());
/// }
/// ```
pub struct DeviceSession {
    key: DeviceKey,
    ssid: [u8; MAX_SSID_LEN],
    ssid_len: u8,
    rx: Receiver,
    auth_failures: u32,
}

impl DeviceSession {
    /// Start a session with a fresh key pair.
    ///
    /// `ssid` is the network the user picked (≤ 32 bytes). It is shown on the
    /// page and bound into the encryption; pass `b""` to keep the QR code as
    /// small as possible.
    pub fn new<R: CryptoRng + ?Sized>(rng: &mut R, ssid: &[u8]) -> Result<Self, CryptoError> {
        Self::with_key(DeviceKey::generate(rng), ssid)
    }

    /// Start a session from 32 secret random bytes (hardware RNG output).
    pub fn from_secret_bytes(secret: [u8; 32], ssid: &[u8]) -> Result<Self, CryptoError> {
        Self::with_key(DeviceKey::from_secret_bytes(secret), ssid)
    }

    /// Start a session with an existing key.
    pub fn with_key(key: DeviceKey, ssid: &[u8]) -> Result<Self, CryptoError> {
        if ssid.len() > MAX_SSID_LEN {
            return Err(CryptoError::SsidTooLong);
        }
        let mut buf = [0u8; MAX_SSID_LEN];
        buf[..ssid.len()].copy_from_slice(ssid);
        let mut rx = Receiver::new();
        rx.set_allowed_lengths(&FRAME_LENS);
        Ok(Self { key, ssid: buf, ssid_len: ssid.len() as u8, rx, auth_failures: 0 })
    }

    /// The SSID bound to this session.
    pub fn ssid(&self) -> &[u8] {
        &self.ssid[..self.ssid_len as usize]
    }

    /// The session key pair.
    pub fn key(&self) -> &DeviceKey {
        &self.key
    }

    /// The URL to render as a QR code.
    pub fn url(&self, base: &str) -> String {
        url::build_url(base, self.key.public_key(), self.ssid())
    }

    /// Like [`Self::url`], writing into any `fmt::Write` sink.
    pub fn write_url<W: Write>(&self, out: &mut W, base: &str) -> core::fmt::Result {
        url::write_url(out, base, self.key.public_key(), self.ssid())
    }

    /// Feed microphone samples (16 kHz, mono, any chunk size). Returns the
    /// password once a frame has been received and authenticated.
    ///
    /// Frames that fail authentication (other devices' transmissions, stale
    /// pages, corrupted audio) are counted and ignored; keep calling `push`.
    pub fn push(&mut self, pcm: &[i16]) -> Option<Password> {
        let frame = self.rx.push(pcm)?;
        match self.key.open(self.ssid(), frame.as_bytes()) {
            Ok(pw) => Some(pw),
            Err(_) => {
                self.auth_failures += 1;
                None
            }
        }
    }

    /// Meter values for the UI.
    pub fn status(&self) -> RxStatus {
        self.rx.status()
    }

    /// Number of frames that were demodulated but failed decryption.
    pub fn auth_failures(&self) -> u32 {
        self.auth_failures
    }

    /// The underlying modem receiver (diagnostics).
    pub fn receiver(&self) -> &Receiver {
        &self.rx
    }
}

/// Errors of [`encode_for_url`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeError {
    /// The link (QR contents) is malformed.
    Url(UrlError),
    /// The password could not be encrypted.
    Crypto(CryptoError),
}

impl core::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Url(e) => e.fmt(f),
            Self::Crypto(e) => e.fmt(f),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for EncodeError {}

/// Page side: parse the QR URL (or its fragment), encrypt `password` and
/// return the frame to hand to [`crate::Modulator`].
///
/// `eph_secret` must be 32 fresh bytes from a CSPRNG
/// (`crypto.getRandomValues` in a browser).
pub fn encode_for_url(url_or_fragment: &str, password: &[u8], eph_secret: [u8; 32]) -> Result<Frame, EncodeError> {
    let invite = url::parse(url_or_fragment).map_err(EncodeError::Url)?;
    crypto::seal(&invite.device_pk, invite.ssid(), password, eph_secret).map_err(EncodeError::Crypto)
}
