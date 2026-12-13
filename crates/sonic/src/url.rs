//! The QR-code URL: `<base>?v=2#<public key, base64url, 43 chars><ssid, percent-encoded>`.
//!
//! Everything after `#` is a URL fragment, which browsers never send to the
//! server. The public key has a fixed length, so no separator is needed; the
//! SSID part is optional (it is only shown to the user and bound into the
//! encryption context).
//!
//! The query `v=2` is the station's protocol version: which sounds it understands. It is not
//! secret (the server may see it). Without it the link is from firmware before the chime,
//! which decodes only the classic modem (protocol 1); with `v=2` the station decodes both, and
//! the page plays the chime by default ([`Invite::modems`]).

use alloc::string::String;
use core::fmt::Write;

use crate::crypto::{MAX_SSID_LEN, PUBLIC_KEY_LEN};
use crate::modem::Modem;

/// Address of the hosted page (`web/wifi/`, deployed to Cloudflare by
/// `web/wifi/deploy.sh`). Builds can point elsewhere with `STATION_SONIC_URL`. If the wire protocol
/// ever changes incompatibly, publish the new page under a new path so that
/// old firmware keeps pointing at a page that speaks its protocol.
pub const DEFAULT_BASE_URL: &str = "https://wifi.microstation.ai/";

/// The protocol version this crate's station speaks (the `v` of the link's query): 2 = both
/// modems, the chime by default. Links without a version are protocol 1 (the classic modem
/// only).
pub const PROTOCOL_VERSION: u8 = 2;

/// Number of base64url characters encoding the 32-byte public key.
pub const KEY_CHARS: usize = 43;

/// What the page learns from the URL fragment.
#[derive(Clone, PartialEq, Eq)]
pub struct Invite {
    /// The device's ephemeral public key.
    pub device_pk: [u8; PUBLIC_KEY_LEN],
    /// The station's protocol version (1 if the link carries none).
    pub version: u8,
    ssid: [u8; MAX_SSID_LEN],
    ssid_len: u8,
}

impl Invite {
    /// Build an invite of this protocol version from its parts (fails if the SSID is longer
    /// than 32 bytes).
    pub fn new(device_pk: [u8; PUBLIC_KEY_LEN], ssid: &[u8]) -> Result<Self, UrlError> {
        if ssid.len() > MAX_SSID_LEN {
            return Err(UrlError::SsidTooLong);
        }
        let mut buf = [0u8; MAX_SSID_LEN];
        buf[..ssid.len()].copy_from_slice(ssid);
        Ok(Self { device_pk, version: PROTOCOL_VERSION, ssid: buf, ssid_len: ssid.len() as u8 })
    }

    /// The sounds the station understands, the one to play by default first: the chime and the
    /// classic modem as its fallback (protocol 2 and later), or only the classic modem
    /// (firmware before the chime: a link without a version).
    pub fn modems(&self) -> &'static [Modem] {
        if self.version >= 2 {
            &[Modem::Chime, Modem::Classic]
        } else {
            &[Modem::Classic]
        }
    }

    /// SSID bytes from the URL (empty if the device did not include one).
    pub fn ssid(&self) -> &[u8] {
        &self.ssid[..self.ssid_len as usize]
    }
}

impl core::fmt::Debug for Invite {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Invite {{ version: {}, ssid: {:?}, .. }}", self.version, core::str::from_utf8(self.ssid()))
    }
}

/// URL parse errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlError {
    /// The fragment is missing or shorter than a public key.
    MissingKey,
    /// The key part is not valid base64url.
    BadKey,
    /// Malformed percent-encoding in the SSID part.
    BadSsid,
    /// SSID longer than 32 bytes.
    SsidTooLong,
}

impl core::fmt::Display for UrlError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::MissingKey => "no key in the link",
            Self::BadKey => "malformed key",
            Self::BadSsid => "malformed ssid",
            Self::SsidTooLong => "ssid too long",
        })
    }
}

#[cfg(feature = "std")]
impl std::error::Error for UrlError {}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn b64_val(c: u8) -> Option<u32> {
    Some(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'-' => 62,
        b'_' => 63,
        _ => return None,
    } as u32)
}

/// Write the fragment payload (without `#`).
pub fn write_fragment<W: Write>(out: &mut W, device_pk: &[u8; PUBLIC_KEY_LEN], ssid: &[u8]) -> core::fmt::Result {
    // 32 bytes -> 10 full groups of 3 bytes + 2 bytes
    for chunk in device_pk.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let v = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        let n = chunk.len() + 1;
        for i in 0..n {
            out.write_char(B64[(v >> (18 - 6 * i)) as usize & 63] as char)?;
        }
    }
    for &b in ssid.iter().take(MAX_SSID_LEN) {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.write_char(b as char)?;
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.write_char('%')?;
            out.write_char(HEX[(b >> 4) as usize] as char)?;
            out.write_char(HEX[(b & 15) as usize] as char)?;
        }
    }
    Ok(())
}

/// Write the complete URL for the QR code into any `fmt::Write` sink
/// (e.g. a `heapless::String`): `base`, the protocol version as the query (`?v=2`, or `&v=2`
/// if `base` has a query already), then the fragment.
pub fn write_url<W: Write>(out: &mut W, base: &str, device_pk: &[u8; PUBLIC_KEY_LEN], ssid: &[u8]) -> core::fmt::Result {
    out.write_str(base)?;
    out.write_char(if base.contains('?') { '&' } else { '?' })?;
    write!(out, "v={PROTOCOL_VERSION}#")?;
    write_fragment(out, device_pk, ssid)
}

/// Build the complete URL for the QR code.
pub fn build_url(base: &str, device_pk: &[u8; PUBLIC_KEY_LEN], ssid: &[u8]) -> String {
    let mut s = String::with_capacity(base.len() + 5 + KEY_CHARS + ssid.len() * 3);
    write_url(&mut s, base, device_pk, ssid).expect("writing to a String cannot fail");
    s
}

/// The protocol version in the query of `head` (the part of a link before `#`): the value of
/// its `v` parameter, 1 if there is none (or it is not a number).
fn query_version(head: &str) -> u8 {
    let Some(q) = head.split_once('?').map(|(_, q)| q) else {
        return 1;
    };
    q.split('&')
        .find_map(|p| p.strip_prefix("v="))
        .and_then(|v| v.parse::<u8>().ok())
        .filter(|&v| v >= 1)
        .unwrap_or(1)
}

/// Parse a full URL (`https://…/?v=2#…`), the part from the query on (`?v=2#…`, what a page
/// has as `location.search + location.hash`), a `#fragment` or a bare fragment. Without a
/// query the link is protocol 1.
pub fn parse(input: &str) -> Result<Invite, UrlError> {
    let (version, frag) = match input.rfind('#') {
        Some(i) => (query_version(&input[..i]), &input[i + 1..]),
        None => (1, input),
    };
    let bytes = frag.as_bytes();
    if bytes.len() < KEY_CHARS {
        return Err(UrlError::MissingKey);
    }
    let (key, rest) = bytes.split_at(KEY_CHARS);
    let mut pk = [0u8; PUBLIC_KEY_LEN];
    let mut acc = 0u32;
    let mut bits = 0;
    let mut n = 0;
    for &c in key {
        acc = acc << 6 | b64_val(c).ok_or(UrlError::BadKey)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            pk[n] = (acc >> bits) as u8;
            n += 1;
        }
    }
    // 43 chars carry 258 bits: the two spare bits must be zero (canonical form)
    if acc & 0b11 != 0 {
        return Err(UrlError::BadKey);
    }

    let mut ssid = [0u8; MAX_SSID_LEN];
    let mut len = 0;
    let mut i = 0;
    while i < rest.len() {
        let b = if rest[i] == b'%' {
            if i + 2 >= rest.len() {
                return Err(UrlError::BadSsid);
            }
            let h = (rest[i + 1] as char).to_digit(16).ok_or(UrlError::BadSsid)?;
            let l = (rest[i + 2] as char).to_digit(16).ok_or(UrlError::BadSsid)?;
            i += 3;
            (h << 4 | l) as u8
        } else {
            i += 1;
            rest[i - 1]
        };
        if len == MAX_SSID_LEN {
            return Err(UrlError::SsidTooLong);
        }
        ssid[len] = b;
        len += 1;
    }
    Ok(Invite { device_pk: pk, version, ssid, ssid_len: len as u8 })
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    #[test]
    fn round_trip() {
        let mut pk = [0u8; 32];
        for (i, b) in pk.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(73).wrapping_add(200);
        }
        for ssid in [&b""[..], b"HomeNet", b"My WiFi 5G!", "Кафе №1".as_bytes(), &[0xff, 0x00, b'%', b'#'], &[b'x'; 32]] {
            let url = build_url(DEFAULT_BASE_URL, &pk, ssid);
            assert!(url.starts_with(&alloc::format!("{DEFAULT_BASE_URL}?v=2#")));
            assert!(url.is_ascii());
            let inv = parse(&url).unwrap();
            assert_eq!(inv.device_pk, pk);
            assert_eq!(inv.ssid(), ssid);
            assert_eq!(inv.version, 2);
            assert_eq!(inv.modems(), [Modem::Chime, Modem::Classic]);
            // what the page passes: the query and the fragment
            assert_eq!(parse(&url[url.find('?').unwrap()..]).unwrap(), inv);
            // bare fragment and "#fragment" forms: no version, the classic modem only
            let frag = &url[url.find('#').unwrap()..];
            let v1 = Invite { version: 1, ..inv.clone() };
            assert_eq!(parse(frag).unwrap(), v1);
            assert_eq!(parse(&frag[1..]).unwrap(), v1);
            assert_eq!(v1.modems(), [Modem::Classic]);
        }
    }

    #[test]
    fn url_is_short() {
        let pk = [0xabu8; 32];
        assert_eq!(build_url(DEFAULT_BASE_URL, &pk, b"").len(), DEFAULT_BASE_URL.len() + 48);
        // fits QR version 5-L (106 bytes) with a typical SSID
        assert!(build_url(DEFAULT_BASE_URL, &pk, b"ExampleNet-2").len() <= 106);
    }

    #[test]
    fn links_of_old_firmware() {
        // what firmware before the chime puts into its QR code: no query, protocol 1
        let old = std::format!("{DEFAULT_BASE_URL}#{}HomeNet", "A".repeat(43));
        let inv = parse(&old).unwrap();
        assert_eq!((inv.version, inv.ssid()), (1, &b"HomeNet"[..]));
        assert_eq!(inv.modems(), [Modem::Classic]);
        // a query without a version (a messenger's tracking parameter) is protocol 1 too
        let tracked = std::format!("{DEFAULT_BASE_URL}?fbclid=x#{}", "A".repeat(43));
        assert_eq!(parse(&tracked).unwrap().version, 1);
    }

    #[test]
    fn version_in_the_query() {
        let key = "A".repeat(43);
        for (link, v) in [
            (std::format!("https://x/?v=2#{key}"), 2),
            (std::format!("https://x/?a=1&v=2&b#{key}"), 2),
            (std::format!("?v=3#{key}"), 3),
            (std::format!("https://x/?v=two#{key}"), 1),
            (std::format!("https://x/?v=0#{key}"), 1),
            (std::format!("https://x/?vv=2#{key}"), 1),
        ] {
            assert_eq!(parse(&link).unwrap().version, v, "{link}");
        }
        // a base with a query of its own gets `&v=2`
        let url = build_url("https://x/setup?lang=de", &[0; 32], b"");
        assert_eq!(url, std::format!("https://x/setup?lang=de&v=2#{key}"));
        assert_eq!(parse(&url).unwrap().version, 2);
    }

    #[test]
    fn known_encoding() {
        let pk = [0u8; 32];
        let url = build_url("x", &pk, b"a b");
        assert_eq!(url, std::format!("x?v=2#{}a%20b", "A".repeat(43)));
        let pk = [0xffu8; 32];
        let url = build_url("x", &pk, b"");
        assert_eq!(url, std::format!("x?v=2#{}8", "_".repeat(42)));
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(parse("https://microstation.example/w").unwrap_err(), UrlError::MissingKey);
        assert_eq!(parse("#abc").unwrap_err(), UrlError::MissingKey);
        let bad = std::format!("#{}", "!".repeat(43));
        assert_eq!(parse(&bad).unwrap_err(), UrlError::BadKey);
        // non-canonical trailing bits
        let bad = std::format!("#{}B", "A".repeat(42));
        assert_eq!(parse(&bad).unwrap_err(), UrlError::BadKey);
        let key = "A".repeat(43);
        assert_eq!(parse(&std::format!("#{key}%4")).unwrap_err(), UrlError::BadSsid);
        assert_eq!(parse(&std::format!("#{key}%zz")).unwrap_err(), UrlError::BadSsid);
        assert_eq!(parse(&std::format!("#{key}{}", "a".repeat(33))).unwrap_err(), UrlError::SsidTooLong);
    }

    #[test]
    fn invite_new_checks_ssid() {
        assert!(Invite::new([1; 32], &[0; 32]).is_ok());
        assert_eq!(Invite::new([1; 32], &[0; 33]).unwrap_err(), UrlError::SsidTooLong);
    }
}
