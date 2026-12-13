//! WebAssembly interface of the WiFi setup page.
//!
//! Plain C ABI, no imports, so the module can be instantiated with
//! `WebAssembly.instantiate(bytes, {})` in any browser and in node. The
//! caller supplies the randomness (32 bytes from `crypto.getRandomValues`).
//!
//! Call sequence (see `web/wifi/src/sonic-glue.js`):
//!
//! 1. `p = sonic_alloc(n)` and copy the link (the page's `location.search + location.hash`, or
//!    the whole URL) / password / seed into wasm memory,
//! 2. `sonic_parse(link, len, ssid_out)` to show the SSID, `sonic_modems(link, len)` for the
//!    sounds the station understands,
//! 3. `sonic_encode(link, len, pw, len, seed, rate, modem)` → length of a complete
//!    WAV file (16-bit mono) that starts at `sonic_out_ptr()`,
//! 4. `sonic_free(p, n)`.
//!
//! Modems: [`MODEM_CHIME`] (0) and [`MODEM_CLASSIC`] (1). A link with the protocol version
//! (`?v=2`, the station decodes both) gets the chime by default and the classic sound as the
//! fallback; a link without it (firmware before the chime) only the classic sound.
//!
//! Negative return values are error codes (`ERR_*`).

use std::sync::Mutex;

use sonic::crypto::CryptoError;
use sonic::url::UrlError;
use sonic::{crypto, url, EncodeError, Modem};

/// The link contains no key (page opened without scanning the QR code).
pub const ERR_NO_KEY: i32 = -1;
/// The key in the link is malformed.
pub const ERR_BAD_KEY: i32 = -2;
/// The SSID part of the link is malformed.
pub const ERR_BAD_SSID: i32 = -3;
/// Password longer than 64 bytes.
pub const ERR_PASSWORD_TOO_LONG: i32 = -10;
/// Unsupported sample rate.
pub const ERR_SAMPLE_RATE: i32 = -20;
/// The station behind the link does not understand this sound (or no such modem).
pub const ERR_MODEM: i32 = -30;

/// The pentatonic chime.
pub const MODEM_CHIME: u32 = 0;
/// The classic multi-tone sound.
pub const MODEM_CLASSIC: u32 = 1;

fn modem_of(code: u32) -> Option<Modem> {
    match code {
        MODEM_CHIME => Some(Modem::Chime),
        MODEM_CLASSIC => Some(Modem::Classic),
        _ => None,
    }
}
/// Anything else.
pub const ERR_INTERNAL: i32 = -99;

static OUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());

fn url_err(e: UrlError) -> i32 {
    match e {
        UrlError::MissingKey => ERR_NO_KEY,
        UrlError::BadKey => ERR_BAD_KEY,
        UrlError::BadSsid | UrlError::SsidTooLong => ERR_BAD_SSID,
    }
}

fn crypto_err(e: CryptoError) -> i32 {
    match e {
        CryptoError::PasswordTooLong => ERR_PASSWORD_TOO_LONG,
        CryptoError::BadPublicKey => ERR_BAD_KEY,
        CryptoError::SsidTooLong => ERR_BAD_SSID,
        _ => ERR_INTERNAL,
    }
}

/// Interface version; bumped on incompatible changes of this ABI.
#[no_mangle]
pub extern "C" fn sonic_version() -> u32 {
    2
}

/// Allocate `len` bytes inside the wasm memory.
#[no_mangle]
pub extern "C" fn sonic_alloc(len: usize) -> *mut u8 {
    let mut v = vec![0u8; len.max(1)].into_boxed_slice();
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p
}

/// Wipe and free a buffer obtained from [`sonic_alloc`].
///
/// # Safety
/// `ptr`/`len` must come from one `sonic_alloc(len)` call and not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn sonic_free(ptr: *mut u8, len: usize) {
    if ptr.is_null() {
        return;
    }
    let len = len.max(1);
    // SAFETY: per the contract this is exactly the boxed slice leaked by `sonic_alloc`.
    let mut b = unsafe { Box::from_raw(core::ptr::slice_from_raw_parts_mut(ptr, len)) };
    // passwords and seeds pass through these buffers: do not leave them in freed memory
    for x in b.iter_mut() {
        unsafe { core::ptr::write_volatile(x, 0) };
    }
    drop(b);
}

unsafe fn bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if len == 0 || ptr.is_null() {
        &[]
    } else {
        // SAFETY: the caller passes a region it obtained from `sonic_alloc`.
        unsafe { core::slice::from_raw_parts(ptr, len) }
    }
}

unsafe fn invite(link: *const u8, link_len: usize) -> Result<url::Invite, i32> {
    let text = core::str::from_utf8(unsafe { bytes(link, link_len) }).map_err(|_| ERR_BAD_KEY)?;
    url::parse(text).map_err(url_err)
}

/// Parse the link. Returns the SSID length (0‥32) and copies the
/// SSID bytes to `ssid_out` (which must have room for 32 bytes), or a
/// negative error code.
///
/// # Safety
/// `link` must point to `link_len` readable bytes, `ssid_out` to 32 writable bytes.
#[no_mangle]
pub unsafe extern "C" fn sonic_parse(link: *const u8, link_len: usize, ssid_out: *mut u8) -> i32 {
    match unsafe { invite(link, link_len) } {
        Ok(inv) => {
            let ssid = inv.ssid();
            if !ssid_out.is_null() {
                // SAFETY: the caller provides 32 writable bytes; an SSID is at most 32 bytes.
                unsafe { core::ptr::copy_nonoverlapping(ssid.as_ptr(), ssid_out, ssid.len()) };
            }
            ssid.len() as i32
        }
        Err(e) => e,
    }
}

/// The sounds the station behind the link understands: a bit mask, bit [`MODEM_CHIME`] and bit
/// [`MODEM_CLASSIC`] (3 for a link with `?v=2`; 2, the classic sound only, for a link without
/// a version). The default is the chime when it is there. A negative error code if the link is
/// broken.
///
/// # Safety
/// `link` must point to `link_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn sonic_modems(link: *const u8, link_len: usize) -> i32 {
    match unsafe { invite(link, link_len) } {
        Ok(inv) => inv
            .modems()
            .iter()
            .map(|m| match m {
                Modem::Chime => 1 << MODEM_CHIME,
                Modem::Classic => 1 << MODEM_CLASSIC,
            })
            .sum(),
        Err(e) => e,
    }
}

/// Encrypt `password` for the device named by the link and
/// synthesise the sound of `modem`. `seed` must point to 32 fresh random bytes.
///
/// Returns the byte length of a WAV file (PCM 16-bit mono at `sample_rate`)
/// available at [`sonic_out_ptr`] until the next call, or a negative error code
/// ([`ERR_MODEM`] if the station behind the link does not understand that sound: the chime for
/// a link of firmware before it).
///
/// # Safety
/// All pointers must reference readable regions of the given lengths (`seed`: 32 bytes).
#[no_mangle]
pub unsafe extern "C" fn sonic_encode(
    link: *const u8,
    link_len: usize,
    password: *const u8,
    password_len: usize,
    seed: *const u8,
    sample_rate: u32,
    modem: u32,
) -> i32 {
    let Ok(text) = core::str::from_utf8(unsafe { bytes(link, link_len) }) else {
        return ERR_BAD_KEY;
    };
    let inv = match url::parse(text) {
        Ok(i) => i,
        Err(e) => return url_err(e),
    };
    let Some(modem) = modem_of(modem).filter(|m| inv.modems().contains(m)) else {
        return ERR_MODEM;
    };
    let password = unsafe { bytes(password, password_len) };
    let mut eph = [0u8; 32];
    eph.copy_from_slice(unsafe { bytes(seed, 32) });
    let frame = match sonic::encode_for_url(text, password, eph) {
        Ok(f) => f,
        Err(EncodeError::Url(e)) => return url_err(e),
        Err(EncodeError::Crypto(e)) => return crypto_err(e),
    };
    let Ok(modulator) = modem.modulator(&frame, sample_rate) else {
        return ERR_SAMPLE_RATE;
    };
    let n = modulator.total_samples();
    let Ok(mut out) = OUT.lock() else {
        return ERR_INTERNAL;
    };
    out.clear();
    out.reserve(44 + 2 * n);
    let data_len = (2 * n) as u32;
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for v in modulator {
        out.extend_from_slice(&((v * 32767.0) as i16).to_le_bytes());
    }
    out.len() as i32
}

/// Start of the WAV produced by the last successful [`sonic_encode`].
#[no_mangle]
pub extern "C" fn sonic_out_ptr() -> *const u8 {
    OUT.lock().map(|o| o.as_ptr()).unwrap_or(core::ptr::null())
}

/// Duration in milliseconds of `modem`'s sound for a password of `password_len` bytes (0 for an
/// unknown modem).
#[no_mangle]
pub extern "C" fn sonic_duration_ms(password_len: usize, modem: u32) -> u32 {
    modem_of(modem).map_or(0, |m| m.frame_duration_ms(crypto::frame_len(password_len.min(crypto::MAX_PASSWORD_LEN))))
}
