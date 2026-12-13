//! Minimal base64 (RFC 4648) without tables on the heap. Decoding accepts the standard and the
//! URL-safe alphabet, with or without padding, which covers every use in the protocol
//! (Connect error details: standard; DPoP/JWT segments and PKCE: URL-safe without padding).

use alloc::string::String;
use alloc::vec::Vec;

const STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn encode_with(data: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(alphabet[(n >> 18) as usize & 63] as char);
        out.push(alphabet[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(alphabet[(n >> 6) as usize & 63] as char);
        } else if pad {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(alphabet[n as usize & 63] as char);
        } else if pad {
            out.push('=');
        }
    }
    out
}

/// Standard alphabet with padding (proto3 JSON `bytes`, audio payloads).
pub fn encode(data: &[u8]) -> String {
    encode_with(data, STD, true)
}

/// Standard alphabet without padding (Connect error-detail values).
pub fn encode_nopad(data: &[u8]) -> String {
    encode_with(data, STD, false)
}

/// URL-safe alphabet without padding (JWT segments, PKCE, thumbprints).
pub fn encode_url_nopad(data: &[u8]) -> String {
    encode_with(data, URL, false)
}

fn value(c: u8) -> Option<u32> {
    Some(match c {
        b'A'..=b'Z' => u32::from(c - b'A'),
        b'a'..=b'z' => u32::from(c - b'a') + 26,
        b'0'..=b'9' => u32::from(c - b'0') + 52,
        b'+' | b'-' => 62,
        b'/' | b'_' => 63,
        _ => return None,
    })
}

/// Decodes either alphabet, padded or not. `None` on any other character or a bad length.
pub fn decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    let end = bytes.iter().rposition(|&c| c != b'=').map_or(0, |i| i + 1);
    if bytes.len() - end > 2 {
        return None;
    }
    let body = &bytes[..end];
    if body.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(body.len() / 4 * 3 + 2);
    for chunk in body.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= value(c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc4648_vectors() {
        let cases: [(&[u8], &str); 7] = [
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
        ];
        for (raw, text) in cases {
            assert_eq!(encode(raw), text);
            assert_eq!(encode_nopad(raw), text.trim_end_matches('='));
            assert_eq!(decode(text).as_deref(), Some(raw));
            assert_eq!(decode(text.trim_end_matches('=')).as_deref(), Some(raw));
        }
    }

    #[test]
    fn url_alphabet_and_errors() {
        let raw = [0xfb, 0xff, 0xfe, 0x3e];
        assert_eq!(encode(&raw), "+//+Pg==");
        assert_eq!(encode_url_nopad(&raw), "-__-Pg");
        assert_eq!(decode("-__-Pg").as_deref(), Some(&raw[..]));
        assert_eq!(decode("+//+Pg==").as_deref(), Some(&raw[..]));
        assert_eq!(decode("Zg==="), None);
        assert_eq!(decode("Z"), None);
        assert_eq!(decode("Zm 9"), None);
    }
}
