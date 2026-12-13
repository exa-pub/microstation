//! Firmware version: `major.minor.patch` with the project's pre-releases, ordered as semver.

use core::fmt;

/// `major.minor.patch` and a pre-release rank, packed as
/// `major << 32 | minor << 24 | patch << 8 | rank` so that versions compare as integers (major
/// and minor up to 255, patch up to 65535). The rank orders what follows the numbers as semver
/// does for the pre-releases this project makes:
///
/// * [`Rank::DEVELOPMENT`] (0): any other pre-release, `0.3.1-g1a2b3c4` (a pull request's CI
///   build) or `0.7.0-dev` (a local build);
/// * 1..=254: the release candidate `-rc.N`;
/// * [`Rank::RELEASE`] (255): no pre-release.
///
/// So `0.2.0-dev < 0.2.0-rc.1 < 0.2.0-rc.2 < 0.2.0 < 0.2.1-rc.1`. Build metadata after `+` takes
/// no part. `Version(0)` means "none".
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Version(pub u64);

/// The pre-release rank of a [`Version`].
pub struct Rank;

impl Rank {
    pub const DEVELOPMENT: u8 = 0;
    pub const RELEASE: u8 = 255;
}

impl Version {
    pub const NONE: Version = Version(0);

    /// A release.
    pub const fn new(major: u8, minor: u8, patch: u16) -> Self {
        Version::from_parts(
            (major as u32) << 24 | (minor as u32) << 16 | patch as u32,
            Rank::RELEASE,
        )
    }

    /// Release candidate `n` (1..=254) of `major.minor.patch`.
    pub const fn rc(major: u8, minor: u8, patch: u16, n: u8) -> Self {
        assert!(n >= 1 && n < Rank::RELEASE);
        Version(Version::new(major, minor, patch).0 & !0xFF | n as u64)
    }

    /// From the numbers as the records keep them (`major << 24 | minor << 16 | patch`) and the
    /// rank. A zero `numbers` is [`Version::NONE`].
    pub const fn from_parts(numbers: u32, rank: u8) -> Self {
        if numbers == 0 {
            Version::NONE
        } else {
            Version((numbers as u64) << 8 | rank as u64)
        }
    }

    /// `major << 24 | minor << 16 | patch`: the numbers as the records keep them.
    pub const fn numbers(self) -> u32 {
        (self.0 >> 8) as u32
    }

    /// The pre-release rank: [`Rank::DEVELOPMENT`], `N` of `-rc.N`, or [`Rank::RELEASE`].
    pub const fn rank(self) -> u8 {
        self.0 as u8
    }

    pub const fn major(self) -> u8 {
        (self.numbers() >> 24) as u8
    }

    pub const fn minor(self) -> u8 {
        (self.numbers() >> 16) as u8
    }

    pub const fn patch(self) -> u16 {
        self.numbers() as u16
    }

    pub const fn is_none(self) -> bool {
        self.numbers() == 0
    }

    /// A development build (see the ranks): the station does not look for updates on its own,
    /// whoever flashed it did so on purpose ("Check now" still offers the newest release).
    pub const fn is_development(self) -> bool {
        self.rank() == Rank::DEVELOPMENT
    }

    /// A release candidate `-rc.N`.
    pub const fn is_candidate(self) -> bool {
        self.rank() != Rank::DEVELOPMENT && self.rank() != Rank::RELEASE
    }

    /// Parse `1.4.0`, `v1.4.0`, `1.4` (patch 0), `1.4.0-rc.2`, `1.4.0-g1a2b3c4`, `1.4.0+meta`.
    /// `None` for a candidate number outside 1..=254. `const` so that the firmware can write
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
        let rank = if i < b.len() && b[i] == b'-' {
            match candidate(b, i + 1) {
                Ok(Some(n)) => n,
                Ok(None) => Rank::DEVELOPMENT,
                Err(()) => return None,
            }
        } else {
            Rank::RELEASE
        };
        let v = Version::new(parts[0] as u8, parts[1] as u8, parts[2] as u16);
        Some(Version(v.0 & !0xFF | rank as u64))
    }

    /// [`Version::parse`] for constants.
    pub const fn parse_or_panic(text: &str) -> Version {
        match Version::parse(text) {
            Some(v) => v,
            None => panic!("not a version (expected MAJOR.MINOR.PATCH[-rc.N])"),
        }
    }
}

/// The pre-release from `b[at]` on: `Ok(Some(n))` for exactly `rc.N` (up to a `+`), `Ok(None)`
/// for any other, `Err` for `rc.N` with N outside 1..=254.
const fn candidate(b: &[u8], at: usize) -> Result<Option<u8>, ()> {
    let mut end = at;
    while end < b.len() && b[end] != b'+' {
        end += 1;
    }
    if end < at + 4 || b[at] != b'r' || b[at + 1] != b'c' || b[at + 2] != b'.' {
        return Ok(None);
    }
    let mut n = 0u32;
    let mut i = at + 3;
    while i < end {
        if !b[i].is_ascii_digit() {
            return Ok(None);
        }
        n = n * 10 + (b[i] - b'0') as u32;
        if n > 999 {
            return Err(());
        }
        i += 1;
    }
    if n == 0 || n >= Rank::RELEASE as u32 {
        return Err(());
    }
    Ok(Some(n as u8))
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major(), self.minor(), self.patch())?;
        match self.rank() {
            Rank::RELEASE => Ok(()),
            Rank::DEVELOPMENT => f.write_str("-dev"),
            n => write!(f, "-rc.{n}"),
        }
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
    use std::format;
    use std::string::ToString;

    #[test]
    fn parse_and_order() {
        const V: Version = Version::parse_or_panic("1.4.2");
        assert_eq!(V, Version::new(1, 4, 2));
        assert_eq!(Version::parse("v0.1.0"), Some(Version::new(0, 1, 0)));
        assert_eq!(Version::parse("2.10"), Some(Version::new(2, 10, 0)));
        assert_eq!(Version::parse("1.4.0+g12ab"), Some(Version::new(1, 4, 0)));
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
            "1.2.3-rc.0",
            "1.2.3-rc.255",
            "1.2.3-rc.1000",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad:?}");
        }
        assert!(Version::new(1, 10, 0) > Version::new(1, 9, 500));
        assert!(Version::new(2, 0, 0) > Version::new(1, 255, 65535));
        assert!(Version::NONE.is_none());
    }

    #[test]
    fn pre_releases_order_as_semver() {
        let v = |t: &str| Version::parse(t).unwrap();
        let ordered = [
            "0.1.0",
            "0.2.0-dev",
            "0.2.0-g1a2b3c4",
            "0.2.0-rc.1",
            "0.2.0-rc.2",
            "0.2.0-rc.10",
            "0.2.0-rc.254",
            "0.2.0",
            "0.2.1-rc.1",
            "0.2.1",
            "0.3.0-rc.1",
            "1.0.0-rc.1",
            "1.0.0",
        ];
        for w in ordered.windows(2) {
            if w == ["0.2.0-dev", "0.2.0-g1a2b3c4"] {
                // (two development builds of one version rank the same)
                assert_eq!(v(w[0]), v(w[1]));
            } else {
                assert!(v(w[0]) < v(w[1]), "{} < {}", w[0], w[1]);
            }
        }
        assert_eq!(v("0.2.0-rc.2"), Version::rc(0, 2, 0, 2));
        assert_eq!(v("v0.2.0-rc.2+abc"), Version::rc(0, 2, 0, 2));
        assert_eq!(v("0.2.0-rc.3").to_string(), "0.2.0-rc.3");
        assert_eq!(v("0.2.0-g1a2b3c4").to_string(), "0.2.0-dev");
        assert_eq!(format!("{:?}", v("0.2.0-rc.3")), "v0.2.0-rc.3");
        // the records keep the numbers as before and the rank beside them
        let rc = v("0.2.0-rc.3");
        assert_eq!(rc.numbers(), Version::new(0, 2, 0).numbers());
        assert_eq!(Version::from_parts(rc.numbers(), rc.rank()), rc);
        assert_eq!(Version::from_parts(0, Rank::RELEASE), Version::NONE);
    }

    #[test]
    fn development_builds_and_candidates() {
        for dev in [
            "0.3.1-g1a2b3c4",
            "v0.3.1-g1a2b3c4",
            "0.7.0-dev",
            "1.4.0-beta+g12ab",
            "1.4.0-rc",
            "1.4.0-rc.",
            "1.4.0-rc.1.2",
            "1.4.0-rc1",
        ] {
            let v = Version::parse(dev).unwrap();
            assert!(v.is_development() && !v.is_candidate(), "{dev}");
        }
        for rc in ["0.3.1-rc.1", "v0.3.1-rc.254", "0.3.1-rc.7+g12"] {
            let v = Version::parse(rc).unwrap();
            assert!(v.is_candidate() && !v.is_development(), "{rc}");
        }
        for release in ["0.3.1", "v0.3.1", "1.4.0+g12ab"] {
            let v = Version::parse(release).unwrap();
            assert!(!v.is_development() && !v.is_candidate(), "{release}");
        }
    }
}
