//! The ESP application image format, as far as the updater needs it: a cheap check of the
//! first bytes on the device (is this an application image for this chip?) and a full check of
//! a whole image for the packaging tool and the bootloader model (the same checks the
//! second-stage bootloader runs before it starts an image: segment table, checksum byte,
//! appended SHA-256).
//!
//! ```text
//!  0  magic 0xE9        1  segment count     2  SPI mode        3  SPI speed / size
//!  4  entry address (4)
//!  8  WP pin            9  drive settings (3)                  12  chip id (2)
//! 14  min chip rev     15  min / max chip rev full (2 + 2)     19  reserved (4)
//! 23  hash appended (1 = a SHA-256 of everything before it follows the checksum)
//! 24  segments: load address (4), length (4), data
//!     padding so that the checksum byte is the last of a 16-byte block; checksum = 0xEF xor
//!     all segment data bytes; then the 32 hash bytes
//! ```

use sha2::{Digest, Sha256};

pub const IMAGE_MAGIC: u8 = 0xE9;
pub const IMAGE_HEADER_LEN: usize = 24;
pub const CHIP_ESP32: u16 = 0x0000;
pub const CHIP_ESP32S3: u16 = 0x0009;
/// The bootloader refuses images with more segments.
pub const MAX_SEGMENTS: u8 = 16;

/// The chip id for a known board id.
pub fn chip_of_board(board: &str) -> Option<u16> {
    match board {
        "core2-v13" | "core2-v11" | "core2-v10" => Some(CHIP_ESP32),
        "epaper-1in54-v2" | "esp32-s3-box-3" | "touch-lcd-1in83" | "esp32-s3-box"
        | "s3-box-3-tt21100" | "chd-box-2in8" | "chd-box-3in5" | "assistcore-2in0"
        | "rymcu-bigsmart" | "spotpear-tv" | "cam-lcd-1in83" | "cam-lcd-2in0" | "cam-lcd-3in5"
        | "touch-lcd-1in54" | "touch-lcd-3in5" | "xingzhi-metal" | "es3c28p" | "es3c40p"
        | "aicoders3" | "magiclick-2p5" | "touch-lcd-1in85c" | "sp-box-1in28"
        | "sensecap-watcher" | "chd-s3-eye" | "esp-sparkbot" | "lc-s3-1in54"
        | "genjutech-1in54" | "jiuchuan-s3" | "kevin-sp-v4" | "magiclick-2p4"
        | "magiclick-2p5a1" | "nulllab-vox-v3" | "aipi-lite" | "xingzhi-abs-2in0"
        | "assistcore-1in83" | "lcd-0in85" | "lcd-1in54" | "xzvn-2in4-ml307" | "zhengchen-cam"
        | "movecall-moji" | "movecall-cuican" | "touch-lcd-1in85b" | "cyber-vocat-v20"
        | "cyber-vocat-v21" | "esp-vocat-v10" => Some(CHIP_ESP32S3),
        _ => None,
    }
}

/// The on-device check of the first image bytes (at least 24): an application image for the
/// chip `chip_id`?
pub fn head_is_for_chip(head: &[u8], chip_id: u16) -> bool {
    head.len() >= IMAGE_HEADER_LEN
        && head[0] == IMAGE_MAGIC
        && (1..=MAX_SEGMENTS).contains(&head[1])
        && u16::from_le_bytes([head[12], head[13]]) == chip_id
}

/// The version text of the image's application descriptor (ESP-IDF's `esp_app_desc_t`, which
/// esp-hal's `esp_app_desc!()` puts at the start of the first segment: magic `0xABCD5432` at
/// image offset 32, the version string at offset 48), if the image has one. `head`: the first
/// bytes of the image, at least 80.
pub fn app_desc_version(head: &[u8]) -> Option<&str> {
    let magic = head.get(32..36)?;
    if magic != 0xABCD_5432u32.to_le_bytes() {
        return None;
    }
    let text = head.get(48..80)?;
    let end = text.iter().position(|&b| b == 0).unwrap_or(text.len());
    core::str::from_utf8(&text[..end]).ok()
}

/// Why [`validate`] refused an image.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ImageError {
    /// No image here (first byte is not 0xE9) or shorter than its own header.
    NotAnImage,
    /// Segment count or a segment length is impossible.
    BadSegments,
    /// The data ends before the image does.
    Truncated,
    /// The checksum byte does not match the segment data.
    BadChecksum,
    /// The appended SHA-256 does not match.
    BadHash,
    /// The image carries no SHA-256 (the station's images always do).
    NoHash,
}

impl core::fmt::Display for ImageError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            ImageError::NotAnImage => "not an ESP application image",
            ImageError::BadSegments => "application image has an impossible segment table",
            ImageError::Truncated => "application image is truncated",
            ImageError::BadChecksum => "application image checksum does not match",
            ImageError::BadHash => "application image hash does not match",
            ImageError::NoHash => "application image has no appended SHA-256",
        })
    }
}

/// What [`validate`] found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ImageInfo {
    /// Bytes from the magic to the end of the appended hash.
    pub len: u32,
    pub chip_id: u16,
    pub segments: u8,
    pub entry: u32,
}

/// Check a whole application image the way the second-stage bootloader does (structure,
/// checksum byte, appended SHA-256). `data` may be longer than the image (a slot's contents).
pub fn validate(data: &[u8]) -> Result<ImageInfo, ImageError> {
    if data.len() < IMAGE_HEADER_LEN || data[0] != IMAGE_MAGIC {
        return Err(ImageError::NotAnImage);
    }
    let segments = data[1];
    if segments == 0 || segments > MAX_SEGMENTS {
        return Err(ImageError::BadSegments);
    }
    let mut pos = IMAGE_HEADER_LEN;
    let mut checksum = 0xEFu8;
    for _ in 0..segments {
        let head = data.get(pos..pos + 8).ok_or(ImageError::Truncated)?;
        let len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
        if len > 16 * 1024 * 1024 || !len.is_multiple_of(4) {
            return Err(ImageError::BadSegments);
        }
        pos += 8;
        let body = data.get(pos..pos + len).ok_or(ImageError::Truncated)?;
        for &b in body {
            checksum ^= b;
        }
        pos += len;
    }
    // the checksum is the last byte of the 16-byte block
    let end = (pos + 16) & !15;
    let stored = *data.get(end - 1).ok_or(ImageError::Truncated)?;
    if stored != checksum {
        return Err(ImageError::BadChecksum);
    }
    if data[23] != 1 {
        return Err(ImageError::NoHash);
    }
    let hash = data.get(end..end + 32).ok_or(ImageError::Truncated)?;
    if Sha256::digest(&data[..end])[..] != *hash {
        return Err(ImageError::BadHash);
    }
    Ok(ImageInfo {
        len: (end + 32) as u32,
        chip_id: u16::from_le_bytes([data[12], data[13]]),
        segments,
        entry: u32::from_le_bytes([data[4], data[5], data[6], data[7]]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::test_image;

    #[test]
    fn validates_what_the_builder_makes() {
        let img = test_image(CHIP_ESP32, 7, 5000);
        let info = validate(&img).unwrap();
        assert_eq!(info.len as usize, img.len());
        assert_eq!(info.chip_id, CHIP_ESP32);
        assert_eq!(info.segments, 3);
        assert!(head_is_for_chip(&img, CHIP_ESP32));
        assert!(!head_is_for_chip(&img, CHIP_ESP32S3));
        assert!(!head_is_for_chip(&img[..20], CHIP_ESP32));
        // a slot holds the image followed by old bytes
        let mut slot = img.clone();
        slot.extend_from_slice(&[0xFF; 100]);
        assert_eq!(validate(&slot).unwrap().len as usize, img.len());
    }

    #[test]
    fn every_damage_is_found() {
        let img = test_image(CHIP_ESP32S3, 1, 900);
        assert_eq!(validate(&img[..10]), Err(ImageError::NotAnImage));
        assert_eq!(validate(&[0xFF; 64]), Err(ImageError::NotAnImage));
        for cut in [24, 30, 100, img.len() - 33, img.len() - 1] {
            assert_eq!(validate(&img[..cut]), Err(ImageError::Truncated), "{cut}");
        }
        for at in 0..img.len() {
            let mut bad = img.clone();
            bad[at] ^= 0x10;
            assert!(validate(&bad).is_err(), "byte {at}");
        }
        let mut no_hash = img.clone();
        no_hash[23] = 0;
        assert_eq!(validate(&no_hash), Err(ImageError::NoHash));
    }

    #[test]
    fn application_descriptor() {
        let img = crate::sim::test_image_versioned(CHIP_ESP32, 3, 5000, "1.4.2");
        assert!(validate(&img).is_ok());
        assert_eq!(app_desc_version(&img), Some("1.4.2"));
        assert_eq!(app_desc_version(&img[..79]), None);
        assert_eq!(app_desc_version(&test_image(CHIP_ESP32, 3, 5000)), None);
    }

    #[test]
    fn boards() {
        assert_eq!(chip_of_board("core2-v13"), Some(CHIP_ESP32));
        assert_eq!(chip_of_board("epaper-1in54-v2"), Some(CHIP_ESP32S3));
        assert_eq!(chip_of_board("toaster"), None);
    }
}
