//! Firmware version: `major.minor.patch`, ordered, four bytes.

use core::fmt;

/// `major.minor.patch` packed as `major << 24 | minor << 16 | patch` (major and minor up to
/// 255, patch up to 65535), so that versions compare as integers. `Version(0)` means "none".
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Version(pub u32);

impl Version {
    pub const NONE: Version = Version(0);

    pub const fn new(major: u8, minor: u8, patch: u16) -> Self {
        Version((major as u32) << 24 | (minor as u32) << 16 | patch as u32)
    }

    pub const fn major(self) -> u8 {
        (self.0 >> 24) as u8
    }

    pub const fn minor(self) -> u8 {
        (self.0 >> 16) as u8
    }

    pub const fn patch(self) -> u16 {
        self.0 as u16
    }

    pub const fn is_none(self) -> bool {
        self.0 == 0
    }

    /// Parse `1.4.0`, `v1.4.0`, `1.4` (patch 0). Anything after the numbers that starts with
    /// `-` or `+` (`1.4.0-beta+g12ab`) is ignored: it does not take part in the ordering.
    /// `const` so that the firmware can write
    /// `const RUNNING: Version = Version::parse_or_panic(env!("CARGO_PKG_VERSION"));`.
    pub const fn parse(text: &str) -> Option<Version> {
        let b = text.as_bytes();
        let mut i = 0;
        if !b.is_empty() && (b[0] == b'v' || b[0] == b'V') {
            i = 1;
        }
        let mut parts = [0u32; 3];
        let mut part = 0;
        let mut digits = 0;
        while i < b.len() {
            let c = b[i];
            if c.is_ascii_digit() {
                parts[part] = parts[part] * 10 + (c - b'0') as u32;
                digits += 1;
                if parts[part] > 65535 || digits > 5 {
                    return None;
                }
            } else if c == b'.' {
                if digits == 0 || part == 2 {
                    return None;
                }
                part += 1;
                digits = 0;
            } else if c == b'-' || c == b'+' {
                break;
            } else {
                return None;
            }
            i += 1;
        }
        if digits == 0 || part == 0 || parts[0] > 255 || parts[1] > 255 {
            return None;
        }
        Some(Version::new(
            parts[0] as u8,
            parts[1] as u8,
            parts[2] as u16,
        ))
    }

    /// A development build: the version text has a pre-release part (`0.3.1-g1a2b3c4`, a
    /// pull request's CI build; `0.7.0-dev`, a local build). It is compared as its numbers
    /// (`0.3.1`), and the station does not look for updates on its own: whoever flashed it did
    /// so on purpose ("Check now" still offers the newest release). Build metadata after `+`
    /// does not make a development build.
    pub const fn is_development(text: &str) -> bool {
        let b = text.as_bytes();
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'-' => return true,
                b'+' => return false,
                _ => i += 1,
            }
        }
        false
    }

    /// [`Version::parse`] for constants.
    pub const fn parse_or_panic(text: &str) -> Version {
        match Version::parse(text) {
            Some(v) => v,
            None => panic!("not a version (expected MAJOR.MINOR.PATCH)"),
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major(), self.minor(), self.patch())
    }
}

impl fmt::Debug for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{self}")
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::string::ToString;

    #[test]
    fn parse_and_order() {
        const V: Version = Version::parse_or_panic("1.4.2");
        assert_eq!(V, Version::new(1, 4, 2));
        assert_eq!(Version::parse("v0.1.0"), Some(Version::new(0, 1, 0)));
        assert_eq!(Version::parse("2.10"), Some(Version::new(2, 10, 0)));
        assert_eq!(
            Version::parse("1.4.0-beta+g12ab"),
            Some(Version::new(1, 4, 0))
        );
        assert_eq!(Version::new(1, 4, 65535).to_string(), "1.4.65535");
        for bad in [
            "",
            "1",
            "1.",
            ".1",
            "1..2",
            "1.2.3.4",
            "256.0.0",
            "1.256.0",
            "1.2.65536",
            "a.b.c",
            "1.2.x",
            "1,2",
            "v",
            "1.2.3 ",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad:?}");
        }
        assert!(Version::new(1, 10, 0) > Version::new(1, 9, 500));
        assert!(Version::new(2, 0, 0) > Version::new(1, 255, 65535));
        assert!(Version::NONE.is_none());
    }

    #[test]
    fn development_builds() {
        for dev in [
            "0.3.1-g1a2b3c4",
            "v0.3.1-g1a2b3c4",
            "0.7.0-dev",
            "1.4.0-beta+g12ab",
        ] {
            assert!(Version::is_development(dev), "{dev}");
            assert!(Version::parse(dev).is_some(), "{dev}");
        }
        for release in ["0.3.1", "v0.3.1", "1.4.0+g12ab"] {
            assert!(!Version::is_development(release), "{release}");
        }
    }
}
