//! CRC-32 (reflected, polynomial 0xEDB88320), bit by bit: it only ever runs over a few dozen
//! bytes (an otadata entry, a package header, the state record), so no table.

/// The ESP ROM's `esp_rom_crc32_le(init, data)`: the register starts at `!init` and the result
/// is inverted. `rom_crc32_le(0, data)` is the ordinary CRC-32 (zlib, PNG, Ethernet).
pub fn rom_crc32_le(init: u32, data: &[u8]) -> u32 {
    let mut crc = !init;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Ordinary CRC-32 (the one `zlib.crc32` computes).
pub fn crc32(data: &[u8]) -> u32 {
    rom_crc32_le(0, data)
}

/// The checksum the second-stage bootloader expects in an otadata entry: over the four bytes of
/// the sequence number, `esp_rom_crc32_le(UINT32_MAX, &seq, 4)`.
pub fn otadata_crc(seq: u32) -> u32 {
    rom_crc32_le(u32::MAX, &seq.to_le_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_values() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
        // entries written by the ESP-IDF bootloader / esp-bootloader-esp-idf's test vectors
        assert_eq!(
            otadata_crc(1),
            u32::from_le_bytes([154, 152, 67, 71]),
            "seq 1"
        );
        assert_eq!(otadata_crc(2), u32::from_le_bytes([116, 55, 246, 85]));
        assert_eq!(otadata_crc(3), u32::from_le_bytes([17, 80, 74, 237]));
        // a zeroed entry can never look valid
        assert_ne!(otadata_crc(0), 0);
    }
}
