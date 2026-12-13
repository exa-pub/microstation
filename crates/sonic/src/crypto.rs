//! Password encryption for the acoustic channel.
//!
//! ```text
//! device (per setup session)            page (per transmission)
//!   sk_d, pk_d = X25519 keygen            sk_p, pk_p = X25519 keygen
//!   QR: .../w#<pk_d><ssid>     ───────►   shared = X25519(sk_p, pk_d)
//!                                         key ‖ nonce = HKDF-SHA256(salt = LABEL, ikm = shared,
//!                                                       info = pk_d ‖ pk_p ‖ len(ssid) ‖ ssid)
//!                                         pt  = len(pw) ‖ pw ‖ 0-padding   (16/32/48/65 bytes)
//!                                         ct, tag = ChaCha20-Poly1305(key, nonce, aad = len(ssid) ‖ ssid, pt)
//!   frame = pk_p ‖ ct ‖ tag[..8]  ◄─────  (sent as sound)
//! ```
//!
//! Both key pairs are ephemeral, so recording the sound (even together with
//! the QR code and the page source) does not reveal the password, and old
//! recordings are useless for later sessions. See the design document for
//! the full security discussion.

use chacha20poly1305::{aead::inout::InOutBuf, AeadInOut, ChaCha20Poly1305, KeyInit};
use hkdf::Hkdf;
use rand_core::CryptoRng;
use sha2::Sha256;
use subtle::ConstantTimeEq;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, Zeroizing};

use crate::Frame;

/// Length of an X25519 public key.
pub const PUBLIC_KEY_LEN: usize = 32;
/// Length of the (truncated) Poly1305 tag carried in a frame.
pub const TAG_LEN: usize = 8;
/// Longest supported password in bytes (a WPA2 hex PSK is 64 characters).
pub const MAX_PASSWORD_LEN: usize = 64;
/// Longest SSID in bytes.
pub const MAX_SSID_LEN: usize = 32;
/// Plaintext bucket sizes. The password is padded to the smallest bucket that
/// holds `1 + len` bytes, so only the bucket (not the exact length) leaks.
pub const PADDED_LENS: [usize; 4] = [16, 32, 48, 65];
/// The four possible frame lengths (`32 + bucket + 8`).
pub const FRAME_LENS: [u8; 4] = [56, 72, 88, 105];
/// Longest frame.
pub const MAX_FRAME_LEN: usize = 105;

const LABEL: &[u8] = b"m5grok-sonic/v1";

/// Errors of the crypto layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoError {
    /// Password longer than [`MAX_PASSWORD_LEN`].
    PasswordTooLong,
    /// SSID longer than [`MAX_SSID_LEN`].
    SsidTooLong,
    /// Frame length is not one of [`FRAME_LENS`].
    BadFrameLength,
    /// The peer public key is a low-order point (all-zero shared secret).
    BadPublicKey,
    /// Authentication failed: wrong session key, wrong SSID or corrupted frame.
    AuthFailed,
    /// Frame authenticated but the padding is malformed (incompatible sender).
    BadPadding,
}

impl core::fmt::Display for CryptoError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::PasswordTooLong => "password too long",
            Self::SsidTooLong => "ssid too long",
            Self::BadFrameLength => "bad frame length",
            Self::BadPublicKey => "bad public key",
            Self::AuthFailed => "authentication failed",
            Self::BadPadding => "bad padding",
        })
    }
}

#[cfg(feature = "std")]
impl std::error::Error for CryptoError {}

/// A decrypted WiFi password. Wiped from memory on drop.
#[derive(Clone)]
pub struct Password {
    len: u8,
    buf: [u8; MAX_PASSWORD_LEN],
}

impl Password {
    /// The raw password bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len as usize]
    }
    /// The password as UTF-8 text, if it is valid UTF-8.
    pub fn as_str(&self) -> Option<&str> {
        core::str::from_utf8(self.as_bytes()).ok()
    }
    /// Length in bytes.
    pub fn len(&self) -> usize {
        self.len as usize
    }
    /// True for an empty password (open network).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for Password {
    fn drop(&mut self) {
        self.buf.zeroize();
        self.len = 0;
    }
}

impl core::fmt::Debug for Password {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Password(<{} bytes>)", self.len)
    }
}

impl PartialEq for Password {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && bool::from(self.buf.ct_eq(&other.buf))
    }
}
impl Eq for Password {}

/// The device's ephemeral key pair for one WiFi setup session.
///
/// Create a fresh one every time the QR code is shown and drop it as soon as
/// the session ends (the secret is wiped on drop).
pub struct DeviceKey {
    secret: StaticSecret,
    public: [u8; PUBLIC_KEY_LEN],
}

impl DeviceKey {
    /// Generate a key pair from a cryptographically secure RNG.
    pub fn generate<R: CryptoRng + ?Sized>(rng: &mut R) -> Self {
        let mut seed = Zeroizing::new([0u8; 32]);
        rng.fill_bytes(&mut seed[..]);
        Self::from_secret_bytes(*seed)
    }

    /// Build the key pair from 32 secret random bytes (e.g. straight from a
    /// hardware RNG when no `rand_core` adapter is at hand).
    pub fn from_secret_bytes(mut secret: [u8; 32]) -> Self {
        let sk = StaticSecret::from(secret);
        secret.zeroize();
        let public = PublicKey::from(&sk).to_bytes();
        Self { secret: sk, public }
    }

    /// The secret scalar (for tests and tooling; never show or store it on the device).
    pub fn secret_bytes(&self) -> [u8; 32] {
        self.secret.to_bytes()
    }

    /// The public key that goes into the QR code.
    pub fn public_key(&self) -> &[u8; PUBLIC_KEY_LEN] {
        &self.public
    }

    /// Decrypt a received frame. `ssid` must be exactly the SSID bytes that
    /// were put into the QR URL (empty if none).
    pub fn open(&self, ssid: &[u8], frame: &[u8]) -> Result<Password, CryptoError> {
        if ssid.len() > MAX_SSID_LEN {
            return Err(CryptoError::SsidTooLong);
        }
        let padded = match FRAME_LENS.iter().position(|&l| l as usize == frame.len()) {
            Some(i) => PADDED_LENS[i],
            None => return Err(CryptoError::BadFrameLength),
        };
        let mut page_pk = [0u8; PUBLIC_KEY_LEN];
        page_pk.copy_from_slice(&frame[..PUBLIC_KEY_LEN]);
        let ct = &frame[PUBLIC_KEY_LEN..PUBLIC_KEY_LEN + padded];
        let tag = &frame[PUBLIC_KEY_LEN + padded..];

        let shared = self.secret.diffie_hellman(&PublicKey::from(page_pk));
        if !shared.was_contributory() {
            return Err(CryptoError::BadPublicKey);
        }
        let (cipher, nonce) = derive(shared.as_bytes(), &self.public, &page_pk, ssid);
        let aad = Aad::new(ssid);

        // The tag is truncated, so the library's own verification cannot be
        // used. Decrypt (ChaCha20 is its own inverse), then re-encrypt the
        // candidate plaintext to recompute the tag and compare in constant time.
        let mut pt = Zeroizing::new([0u8; 65]);
        pt[..padded].copy_from_slice(ct);
        cipher
            .encrypt_inout_detached(&nonce.into(), aad.as_bytes(), InOutBuf::from(&mut pt[..padded]))
            .map_err(|_| CryptoError::AuthFailed)?;
        let mut check = Zeroizing::new([0u8; 65]);
        check[..padded].copy_from_slice(&pt[..padded]);
        let full_tag = cipher
            .encrypt_inout_detached(&nonce.into(), aad.as_bytes(), InOutBuf::from(&mut check[..padded]))
            .map_err(|_| CryptoError::AuthFailed)?;
        if !bool::from(full_tag[..TAG_LEN].ct_eq(tag)) {
            return Err(CryptoError::AuthFailed);
        }

        let len = pt[0] as usize;
        if len > MAX_PASSWORD_LEN || len + 1 > padded || pt[1 + len..padded].iter().any(|&b| b != 0) {
            return Err(CryptoError::BadPadding);
        }
        let mut out = Password { len: len as u8, buf: [0; MAX_PASSWORD_LEN] };
        out.buf[..len].copy_from_slice(&pt[1..1 + len]);
        Ok(out)
    }
}

impl core::fmt::Debug for DeviceKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("DeviceKey(..)")
    }
}

/// Encrypt `password` for the device whose public key came from the QR code.
///
/// `eph_secret` must be 32 fresh random bytes (the page's ephemeral X25519
/// secret); it is consumed and wiped. `ssid` must be the SSID bytes from the
/// QR URL (empty if none).
pub fn seal(
    device_pk: &[u8; PUBLIC_KEY_LEN],
    ssid: &[u8],
    password: &[u8],
    mut eph_secret: [u8; 32],
) -> Result<Frame, CryptoError> {
    if password.len() > MAX_PASSWORD_LEN {
        eph_secret.zeroize();
        return Err(CryptoError::PasswordTooLong);
    }
    if ssid.len() > MAX_SSID_LEN {
        eph_secret.zeroize();
        return Err(CryptoError::SsidTooLong);
    }
    let sk = StaticSecret::from(eph_secret);
    eph_secret.zeroize();
    let page_pk = PublicKey::from(&sk).to_bytes();
    let shared = sk.diffie_hellman(&PublicKey::from(*device_pk));
    if !shared.was_contributory() {
        return Err(CryptoError::BadPublicKey);
    }
    let (cipher, nonce) = derive(shared.as_bytes(), device_pk, &page_pk, ssid);
    let aad = Aad::new(ssid);

    let padded = padded_len(password.len());
    let mut pt = Zeroizing::new([0u8; 65]);
    pt[0] = password.len() as u8;
    pt[1..1 + password.len()].copy_from_slice(password);
    let tag = cipher
        .encrypt_inout_detached(&nonce.into(), aad.as_bytes(), InOutBuf::from(&mut pt[..padded]))
        .map_err(|_| CryptoError::AuthFailed)?;

    let mut frame = Frame::new();
    frame.extend(&page_pk);
    frame.extend(&pt[..padded]);
    frame.extend(&tag[..TAG_LEN]);
    Ok(frame)
}

/// Like [`seal`], drawing the ephemeral secret from `rng`.
pub fn seal_with_rng<R: CryptoRng + ?Sized>(
    rng: &mut R,
    device_pk: &[u8; PUBLIC_KEY_LEN],
    ssid: &[u8],
    password: &[u8],
) -> Result<Frame, CryptoError> {
    let mut seed = [0u8; 32];
    rng.fill_bytes(&mut seed);
    seal(device_pk, ssid, password, seed)
}

/// Size of the padded plaintext for a password of `len` bytes.
pub fn padded_len(len: usize) -> usize {
    *PADDED_LENS.iter().find(|&&b| b > len).unwrap_or(&65)
}

/// Frame length produced by [`seal`] for a password of `len` bytes.
pub fn frame_len(len: usize) -> usize {
    PUBLIC_KEY_LEN + padded_len(len) + TAG_LEN
}

struct Aad {
    buf: [u8; 1 + MAX_SSID_LEN],
    len: usize,
}

impl Aad {
    fn new(ssid: &[u8]) -> Self {
        let mut buf = [0u8; 1 + MAX_SSID_LEN];
        buf[0] = ssid.len() as u8;
        buf[1..1 + ssid.len()].copy_from_slice(ssid);
        Self { buf, len: 1 + ssid.len() }
    }
    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

fn derive(
    shared: &[u8; 32],
    device_pk: &[u8; 32],
    page_pk: &[u8; 32],
    ssid: &[u8],
) -> (ChaCha20Poly1305, [u8; 12]) {
    let hk = Hkdf::<Sha256>::new(Some(LABEL), shared);
    let mut okm = Zeroizing::new([0u8; 44]);
    let ssid_len = [ssid.len() as u8];
    hk.expand_multi_info(&[device_pk, page_pk, &ssid_len, ssid], &mut okm[..])
        .expect("44 bytes is a valid HKDF-SHA256 output length");
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&okm[..32]);
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&okm[32..]);
    let cipher = ChaCha20Poly1305::new((&*key).into());
    (cipher, nonce)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    fn seed(n: u8) -> [u8; 32] {
        let mut s = [0u8; 32];
        for (i, b) in s.iter_mut().enumerate() {
            *b = n.wrapping_mul(31).wrapping_add(i as u8).wrapping_mul(17) ^ 0xa5;
        }
        s
    }

    #[test]
    fn round_trip_all_lengths() {
        let dev = DeviceKey::from_secret_bytes(seed(1));
        for len in 0..=MAX_PASSWORD_LEN {
            let pw: Vec<u8> = (0..len).map(|i| b'!' + (i as u8 % 90)).collect();
            let frame = seal(dev.public_key(), b"HomeNet", &pw, seed(len as u8 + 2)).unwrap();
            assert_eq!(frame.len(), frame_len(len));
            assert!(FRAME_LENS.contains(&(frame.len() as u8)));
            let out = dev.open(b"HomeNet", frame.as_bytes()).unwrap();
            assert_eq!(out.as_bytes(), &pw[..]);
        }
        assert_eq!(frame_len(0), 56);
        assert_eq!(frame_len(12), 56);
        assert_eq!(frame_len(15), 56);
        assert_eq!(frame_len(16), 72);
        assert_eq!(frame_len(47), 88);
        assert_eq!(frame_len(48), 105);
        assert_eq!(frame_len(63), 105);
        assert_eq!(frame_len(64), 105);
    }

    #[test]
    fn rejects_too_long_inputs() {
        let dev = DeviceKey::from_secret_bytes(seed(1));
        assert_eq!(
            seal(dev.public_key(), b"", &[b'x'; 65], seed(2)).unwrap_err(),
            CryptoError::PasswordTooLong
        );
        assert_eq!(
            seal(dev.public_key(), &[b'x'; 33], b"pw", seed(2)).unwrap_err(),
            CryptoError::SsidTooLong
        );
    }

    #[test]
    fn wrong_device_key_fails() {
        let dev = DeviceKey::from_secret_bytes(seed(1));
        let other = DeviceKey::from_secret_bytes(seed(9));
        let frame = seal(dev.public_key(), b"net", b"correct horse", seed(3)).unwrap();
        assert_eq!(other.open(b"net", frame.as_bytes()).unwrap_err(), CryptoError::AuthFailed);
        assert!(dev.open(b"net", frame.as_bytes()).is_ok());
    }

    #[test]
    fn wrong_session_context_fails() {
        let dev = DeviceKey::from_secret_bytes(seed(1));
        let frame = seal(dev.public_key(), b"net", b"correct horse", seed(3)).unwrap();
        for ssid in [&b"net2"[..], b"", b"ne", b"Net"] {
            assert_eq!(dev.open(ssid, frame.as_bytes()).unwrap_err(), CryptoError::AuthFailed);
        }
    }

    #[test]
    fn any_bit_flip_is_detected() {
        let dev = DeviceKey::from_secret_bytes(seed(1));
        let frame = seal(dev.public_key(), b"net", b"hunter2hunter2", seed(4)).unwrap();
        let bytes = frame.as_bytes();
        for i in 0..bytes.len() {
            for bit in 0..8 {
                let mut bad = bytes.to_vec();
                bad[i] ^= 1 << bit;
                let r = dev.open(b"net", &bad);
                // Flipping the top bit of the X25519 u-coordinate is masked by
                // the curve arithmetic (RFC 7748), yet the key derivation
                // hashes the transmitted key bytes, so it still fails.
                assert!(r.is_err(), "flip of byte {i} bit {bit} accepted");
            }
        }
    }

    #[test]
    fn truncation_and_bad_lengths_fail() {
        let dev = DeviceKey::from_secret_bytes(seed(1));
        let frame = seal(dev.public_key(), b"net", b"hunter2", seed(4)).unwrap();
        let b = frame.as_bytes();
        assert_eq!(dev.open(b"net", &b[..55]).unwrap_err(), CryptoError::BadFrameLength);
        assert_eq!(dev.open(b"net", &[]).unwrap_err(), CryptoError::BadFrameLength);
        let mut longer = b.to_vec();
        longer.extend_from_slice(&[0; 16]);
        assert_eq!(dev.open(b"net", &longer).unwrap_err(), CryptoError::AuthFailed);
    }

    #[test]
    fn low_order_point_rejected() {
        let dev = DeviceKey::from_secret_bytes(seed(1));
        let mut frame = [0u8; 56];
        // u = 0 and u = 1 are low-order points
        assert_eq!(dev.open(b"", &frame).unwrap_err(), CryptoError::BadPublicKey);
        frame[0] = 1;
        assert_eq!(dev.open(b"", &frame).unwrap_err(), CryptoError::BadPublicKey);
        assert_eq!(seal(&[0u8; 32], b"", b"pw", seed(2)).unwrap_err(), CryptoError::BadPublicKey);
    }

    #[test]
    fn fresh_ephemeral_gives_unrelated_frames() {
        let dev = DeviceKey::from_secret_bytes(seed(1));
        let a = seal(dev.public_key(), b"net", b"same password", seed(5)).unwrap();
        let b = seal(dev.public_key(), b"net", b"same password", seed(6)).unwrap();
        assert_ne!(a.as_bytes()[..32], b.as_bytes()[..32]);
        assert_ne!(a.as_bytes()[32..], b.as_bytes()[32..]);
        // same inputs are deterministic (the page caches the frame for "replay")
        let c = seal(dev.public_key(), b"net", b"same password", seed(5)).unwrap();
        assert_eq!(a.as_bytes(), c.as_bytes());
    }

    #[test]
    fn length_is_hidden_within_bucket() {
        let dev = DeviceKey::from_secret_bytes(seed(1));
        let a = seal(dev.public_key(), b"", b"12345678", seed(5)).unwrap();
        let b = seal(dev.public_key(), b"", b"123456789012345", seed(5)).unwrap();
        assert_eq!(a.len(), b.len());
    }

    #[test]
    fn known_answer_is_stable() {
        // Guards against accidental changes of the wire format: the page and
        // the firmware are deployed independently.
        let dev = DeviceKey::from_secret_bytes([7u8; 32]);
        let frame = seal(dev.public_key(), b"HomeNet", b"hunter2", [9u8; 32]).unwrap();
        let hex: std::string::String =
            frame.as_bytes().iter().map(|b| std::format!("{b:02x}")).collect();
        std::println!("KAT {hex}");
        assert_eq!(hex, KAT);
    }
    const KAT: &str = "57db4b359f23ae5e146e4e2512056704722506348c150c14753d0c933d04d421f2b30c7cedcaaacedf17dd389a362c8f0fa0cefe0e7f1fa5";

    struct CountingRng(u64);
    impl rand_core::TryRng for CountingRng {
        type Error = core::convert::Infallible;
        fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
            Ok(self.try_next_u64()? as u32)
        }
        fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            Ok(self.0 ^ (self.0 >> 29))
        }
        fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Self::Error> {
            for b in dst.iter_mut() {
                *b = (self.try_next_u64()? >> 24) as u8;
            }
            Ok(())
        }
    }
    impl rand_core::TryCryptoRng for CountingRng {}

    #[test]
    fn rng_api_round_trip() {
        let mut rng = CountingRng(42);
        let dev = DeviceKey::generate(&mut rng);
        let dev2 = DeviceKey::generate(&mut rng);
        assert_ne!(dev.public_key(), dev2.public_key());
        let frame = seal_with_rng(&mut rng, dev.public_key(), b"s", b"pw-from-rng").unwrap();
        assert_eq!(dev.open(b"s", frame.as_bytes()).unwrap().as_str(), Some("pw-from-rng"));
        assert!(dev2.open(b"s", frame.as_bytes()).is_err());
        let again = DeviceKey::from_secret_bytes(dev.secret_bytes());
        assert_eq!(again.public_key(), dev.public_key());
    }
}
