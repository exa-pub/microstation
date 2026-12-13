//! The `x-cursor-checksum` request header: `base64url_nopad(6 obfuscated bytes) + machine_id`.
//!
//! The six bytes encode the wall clock in buckets of 1 000 000 ms (about 16.7 minutes). The
//! header is how `RegisterSandMachine` learns which machine is being registered (protocol spec
//! §2.5).

use alloc::string::String;

use crate::b64;

/// Length of the obfuscated prefix in characters.
pub const PREFIX_LEN: usize = 8;
/// Width of one time bucket.
pub const BUCKET_MILLIS: u64 = 1_000_000;

/// The time bucket of `unix_millis` as the desktop computes it (low 32 bits).
pub fn bucket(unix_millis: u64) -> u32 {
    (unix_millis / BUCKET_MILLIS) as u32
}

/// The six obfuscated bytes for a time bucket.
pub fn obfuscate(bucket: u32) -> [u8; 6] {
    let t = bucket;
    let mut b = [(t >> 8) as u8, t as u8, (t >> 24) as u8, (t >> 16) as u8, (t >> 8) as u8, t as u8];
    let mut prev = 0xA5u8;
    for (i, byte) in b.iter_mut().enumerate() {
        *byte = (*byte ^ prev).wrapping_add(i as u8);
        prev = *byte;
    }
    b
}

/// Builds the header value for the current time and the machine id.
pub fn encode(unix_millis: u64, machine_id: &str) -> String {
    let mut out = b64::encode_url_nopad(&obfuscate(bucket(unix_millis)));
    out.push_str(machine_id);
    out
}

/// A decoded header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checksum<'a> {
    /// The time bucket the client computed.
    pub bucket: u32,
    /// Everything after the prefix.
    pub machine_id: &'a str,
}

impl Checksum<'_> {
    /// Distance in buckets between the client's clock and `unix_millis`.
    pub fn bucket_skew(&self, unix_millis: u64) -> u32 {
        bucket(unix_millis).abs_diff(self.bucket)
    }
}

/// Reverses [`encode`]. `None` if the prefix is not eight base64url characters or its redundant
/// bytes disagree (the low 16 bits of the bucket are encoded twice).
pub fn decode(header: &str) -> Option<Checksum<'_>> {
    if header.len() < PREFIX_LEN || !header.is_char_boundary(PREFIX_LEN) {
        return None;
    }
    let (prefix, machine_id) = header.split_at(PREFIX_LEN);
    let raw = b64::decode(prefix)?;
    if raw.len() != 6 {
        return None;
    }
    let mut plain = [0u8; 6];
    let mut prev = 0xA5u8;
    for i in 0..6 {
        plain[i] = raw[i].wrapping_sub(i as u8) ^ prev;
        prev = raw[i];
    }
    if plain[0] != plain[4] || plain[1] != plain[5] {
        return None;
    }
    let bucket = u32::from_be_bytes([plain[2], plain[3], plain[4], plain[5]]);
    Some(Checksum { bucket, machine_id })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MACHINE: &str = "00000000-0000-4000-8000-000000000000";

    #[test]
    fn spec_test_vector() {
        assert_eq!(obfuscate(bucket(1_761_350_400_000)), [0x45, 0x04, 0x06, 0x1f, 0x03, 0x4a]);
        assert_eq!(encode(1_761_350_400_000, MACHINE), "RQQGHwNK00000000-0000-4000-8000-000000000000");
    }

    #[test]
    fn decode_reverses_encode() {
        for millis in [0u64, 999_999, 1_761_350_400_000, 1_765_300_000_123, u64::from(u32::MAX) * BUCKET_MILLIS + 5] {
            let header = encode(millis, MACHINE);
            let c = decode(&header).expect("decodes");
            assert_eq!(c.bucket, bucket(millis));
            assert_eq!(c.machine_id, MACHINE);
            assert_eq!(c.bucket_skew(millis), 0);
            assert_eq!(c.bucket_skew(millis.saturating_sub(3 * BUCKET_MILLIS)), (millis / BUCKET_MILLIS).min(3) as u32);
        }
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(decode(""), None);
        assert_eq!(decode("short"), None);
        assert_eq!(decode("!!!!!!!!machine"), None);
        // A prefix whose redundant bytes disagree.
        let mut raw = obfuscate(123_456);
        raw[5] ^= 0x10;
        let bad = alloc::format!("{}{}", b64::encode_url_nopad(&raw), MACHINE);
        assert_eq!(decode(&bad), None);
        // No machine id at all still decodes; the caller decides.
        let only = b64::encode_url_nopad(&obfuscate(7));
        assert_eq!(decode(&only).map(|c| c.machine_id), Some(""));
    }
}
