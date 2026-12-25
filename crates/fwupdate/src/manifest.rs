//! The update manifest: a small JSON file next to the packages on any static host.
//!
//! ```json
//! {
//!   "format": 1,
//!   "board": "s3-compact",
//!   "releases": [
//!     { "version": "1.4.0", "url": "s3-compact-1.4.0.gbfw", "size": 3145932,
//!       "sha256": "9f2c...", "boards": ["sticks3", "cores3"], "min_from": "1.2.0",
//!       "rollout": 25, "notes": "..." }
//!   ]
//! }
//! ```
//!
//! * `board`: the image the packages are of (the key is from when each board had its own).
//! * `boards` (optional): the boards this release is for. A station on another one is not offered
//!   it. A board that moved to another image finds that image here, packed for this one, in a
//!   release of its own (docs/decisions/firmware-updates.md).
//! * `url`: absolute, or relative to the manifest's own URL.
//! * `size`: length of the package file. `sha256`: of the application image inside (the same
//!   value as in the package header). The station compares both with the package it gets.
//! * `min_from` (optional): releases that cannot be installed over older versions.
//! * `rollout` (optional, 0..=100, default 100): share of stations the *automatic* check
//!   offers this release to, see [`rollout_bucket`].
//! * Unknown keys are ignored; a `format` above 1 is refused.
//!
//! The manifest is trusted as far as the HTTPS connection it came over is (see README,
//! "Threat model"); it is parsed in place from a caller-provided buffer by a scanner that
//! knows just enough JSON, without allocation.

use core::fmt;

use crate::Version;
use crate::crc::{crc32, rom_crc32_le};
use crate::package::{BoardId, Identity, Origin};

pub const MANIFEST_FORMAT: u64 = 1;
/// Longest URL (after resolving against the manifest's).
pub const MAX_URL: usize = 255;

/// Why a manifest was not used.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ManifestError {
    /// Not the JSON this module understands (byte offset of the problem).
    Syntax(usize),
    /// `format` is newer than this firmware.
    UnsupportedFormat,
    /// The manifest is another image's.
    WrongImage,
    /// A release lacks a field or has an unusable value (index of the release).
    BadRelease(usize),
    /// A URL longer than [`MAX_URL`].
    UrlTooLong,
    /// The manifest did not fit the buffer.
    TooLarge,
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ManifestError::Syntax(at) => write!(f, "update manifest is not valid (byte {at})"),
            ManifestError::UnsupportedFormat => {
                f.write_str("update manifest needs a newer firmware")
            }
            ManifestError::WrongImage => f.write_str("update manifest is for another image"),
            ManifestError::BadRelease(i) => {
                write!(f, "update manifest: release {i} is incomplete")
            }
            ManifestError::UrlTooLong => f.write_str("update manifest: URL too long"),
            ManifestError::TooLarge => f.write_str("update manifest is too large"),
        }
    }
}

/// A URL in a fixed buffer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Url {
    len: u8,
    buf: [u8; MAX_URL],
}

impl Url {
    pub fn new(text: &str) -> Option<Url> {
        let mut u = Url::empty();
        u.push(text.as_bytes()).then_some(u)
    }

    const fn empty() -> Url {
        Url {
            len: 0,
            buf: [0; MAX_URL],
        }
    }

    fn push(&mut self, bytes: &[u8]) -> bool {
        let end = self.len as usize + bytes.len();
        if end > MAX_URL || bytes.iter().any(|b| !(0x21..0x7F).contains(b)) {
            return false;
        }
        self.buf[self.len as usize..end].copy_from_slice(bytes);
        self.len = end as u8;
        true
    }

    pub fn as_str(&self) -> &str {
        // only printable ASCII was pushed
        core::str::from_utf8(&self.buf[..self.len as usize]).unwrap_or("")
    }

    /// `reference` as seen from `base` (the manifest's URL), see [`join`].
    pub fn resolve(base: &str, reference: &str) -> Option<Url> {
        let mut u = Url::empty();
        let ok = join(base, reference)?
            .iter()
            .all(|part| u.push(part.as_bytes()));
        ok.then_some(u)
    }
}

/// `reference` as seen from `base`, in three pieces to concatenate (the station's HTTP client
/// builds redirect targets of any length from them): absolute URLs stay, `//host/path` keeps
/// the scheme, `/path` keeps scheme and host, anything else replaces the last path segment.
/// `None` if `base` has no scheme.
pub fn join<'a>(base: &'a str, reference: &'a str) -> Option<[&'a str; 3]> {
    if reference.starts_with("http://") || reference.starts_with("https://") {
        return Some([reference, "", ""]);
    }
    // (byte loops instead of `str::find`: the generic string searcher is 2 KB of code)
    let b = base.as_bytes();
    let find = |from: usize, what: &[u8]| {
        (from..b.len())
            .find(|&i| what.contains(&b[i]))
            .unwrap_or(b.len())
    };
    let colon = find(0, b":");
    if !b[colon..].starts_with(b"://") {
        return None;
    }
    if reference.starts_with("//") {
        return Some([&base[..colon + 1], reference, ""]);
    }
    let path_start = find(colon + 3, b"/?#");
    if reference.starts_with('/') {
        return Some([&base[..path_start], reference, ""]);
    }
    // strip the query and the last path segment
    let path_end = find(path_start, b"?#");
    let dir_end = (path_start..path_end)
        .rev()
        .find(|&i| b[i] == b'/')
        .map_or(path_end, |i| i + 1);
    let slash = if dir_end == path_start { "/" } else { "" };
    Some([&base[..dir_end], slash, reference])
}

impl fmt::Debug for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.as_str())
    }
}

/// One release of the manifest.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Release {
    pub version: Version,
    pub min_from: Version,
    /// Length of the package file.
    pub size: u32,
    /// SHA-256 of the application image inside the package.
    pub sha256: [u8; 32],
    /// As written in the manifest; [`Url::resolve`] it against the manifest's URL.
    pub url: Url,
    pub rollout: u8,
}

/// Which hundredth of the fleet a station belongs to for one release: 0..=99, from a CRC of
/// the station's id and the release's image hash (so every release draws its early stations
/// anew). The automatic check offers a release with `"rollout": N` to buckets below N.
/// (A CRC, not a cryptographic hash: this spreads stations, it does not hide anything.)
pub fn rollout_bucket(device_id: &[u8], image_sha256: &[u8; 32]) -> u8 {
    let crc = rom_crc32_le(crc32(device_id), &image_sha256[..8]);
    // the high bits of a CRC mix best
    ((crc >> 8) % 100) as u8
}

/// Who is choosing from the manifest.
#[derive(Clone, Copy, Debug)]
pub struct Chooser<'a> {
    pub me: &'a Identity,
    pub origin: Origin,
    /// For the staged rollout (automatic checks only).
    pub device_id: &'a [u8],
    /// An image the automatic check must not offer again (first 8 bytes of its SHA-256): the
    /// one that was just rolled back.
    pub skip_sha8: Option<[u8; 8]>,
    /// The same by version, for when the hash of the failed image is not known.
    pub skip_version: Option<Version>,
}

impl Chooser<'_> {
    fn eligible(&self, r: &Raw) -> bool {
        if !r.for_me || r.min_from > self.me.running {
            return false;
        }
        match self.origin {
            Origin::Auto => {
                r.version > self.me.running
                    && rollout_bucket(self.device_id, &r.sha256) < r.rollout
                    && self.skip_sha8.is_none_or(|s| s != r.sha256[..8])
                    && self.skip_version != Some(r.version)
            }
            // by hand: whatever is the newest this station can install, also the running
            // version again or an older one
            Origin::Owner | Origin::Bot => true,
        }
    }
}

/// Choose the release to install from manifest text: the highest version that this station
/// may install. `Ok(None)`: nothing to do.
///
/// * [`Origin::Auto`]: only versions above the running one, inside the rollout, not the
///   skipped image.
/// * [`Origin::Owner`]: the highest version installable from here, even if it is the running
///   one or older (the caller decides what to tell the user, [`crate::Relation`]).
pub fn choose(json: &[u8], chooser: &Chooser<'_>) -> Result<Option<Release>, ManifestError> {
    let mut p = Scanner { s: json, i: 0 };
    let mut best: Option<Raw> = None;
    let mut first = true;
    while let Some(key) = p.member(&mut first)? {
        match key {
            b"format" => {
                if p.number()? > MANIFEST_FORMAT {
                    return Err(ManifestError::UnsupportedFormat);
                }
            }
            b"board" => {
                let (start, end) = p.string()?;
                if json[start..end] != *chooser.me.image.as_str().as_bytes() {
                    return Err(ManifestError::WrongImage);
                }
            }
            b"releases" => {
                let mut index = 0;
                let mut first = true;
                while p.item(&mut first)? {
                    let r = release(&mut p, index, &chooser.me.board)?;
                    index += 1;
                    if chooser.eligible(&r) && best.is_none_or(|b| r.version > b.version) {
                        best = Some(r);
                    }
                }
            }
            _ => p.skip(0)?,
        }
    }
    p.ws();
    if p.i != p.s.len() {
        return Err(ManifestError::Syntax(p.i));
    }
    let Some(raw) = best else {
        return Ok(None);
    };
    // only the chosen release's URL is decoded
    let (start, end) = raw.url;
    let mut url = Url::empty();
    unescape(&json[start..end], &mut url).map_err(|e| match e {
        ManifestError::Syntax(at) => ManifestError::Syntax(start + at),
        other => other,
    })?;
    Ok(Some(Release {
        version: raw.version,
        min_from: raw.min_from,
        size: raw.size,
        sha256: raw.sha256,
        url,
        rollout: raw.rollout,
    }))
}

/// A release as scanned: the URL still as a range of the manifest text.
#[derive(Clone, Copy)]
struct Raw {
    version: Version,
    min_from: Version,
    size: u32,
    sha256: [u8; 32],
    url: (usize, usize),
    rollout: u8,
    /// It names this station's board, or none.
    for_me: bool,
}

fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn release(p: &mut Scanner<'_>, index: usize, me: &BoardId) -> Result<Raw, ManifestError> {
    let bad = ManifestError::BadRelease(index);
    let mut r = Raw {
        version: Version::NONE,
        min_from: Version::NONE,
        size: 0,
        sha256: [0; 32],
        url: (0, 0),
        rollout: 100,
        for_me: true,
    };
    let mut have_hash = false;
    let mut first = true;
    while let Some(key) = p.member(&mut first)? {
        match key {
            b"version" => r.version = Version::parse(p.text()?).ok_or(bad)?,
            b"min_from" => r.min_from = Version::parse(p.text()?).ok_or(bad)?,
            b"size" => r.size = u32::try_from(p.number()?).map_err(|_| bad)?,
            b"sha256" => {
                let hex = p.text()?.as_bytes();
                if hex.len() != 64 {
                    return Err(bad);
                }
                for (o, pair) in r.sha256.iter_mut().zip(hex.chunks(2)) {
                    *o = hex_digit(pair[0]).ok_or(bad)? << 4 | hex_digit(pair[1]).ok_or(bad)?;
                }
                have_hash = true;
            }
            b"url" => r.url = p.string()?,
            b"rollout" => r.rollout = u8::try_from(p.number()?).map_err(|_| bad)?,
            b"boards" => {
                r.for_me = false;
                let mut first = true;
                while p.item(&mut first)? {
                    r.for_me |= p.text()? == me.as_str();
                }
            }
            _ => p.skip(0)?,
        }
    }
    if r.version.is_none() || r.size == 0 || !have_hash || r.url.1 <= r.url.0 || r.rollout > 100 {
        return Err(bad);
    }
    Ok(r)
}

/// Decode JSON string escapes into `out` (URLs: ASCII only).
fn unescape(raw: &[u8], out: &mut Url) -> Result<(), ManifestError> {
    let mut i = 0;
    while i < raw.len() {
        let c = if raw[i] == b'\\' {
            i += 1;
            match raw.get(i) {
                Some(b'/') => b'/',
                Some(b'u') => {
                    let hex = raw.get(i + 1..i + 5).ok_or(ManifestError::Syntax(i))?;
                    let mut v = 0u32;
                    for &h in hex {
                        v = v << 4 | hex_digit(h).ok_or(ManifestError::Syntax(i))? as u32;
                    }
                    i += 4;
                    u8::try_from(v).map_err(|_| ManifestError::Syntax(i))?
                }
                // quotes, backslashes and control characters have no place in a URL
                _ => return Err(ManifestError::Syntax(i)),
            }
        } else {
            raw[i]
        };
        i += 1;
        if !(0x21..0x7F).contains(&c) {
            return Err(ManifestError::Syntax(i));
        }
        if !out.push(&[c]) {
            return Err(ManifestError::UrlTooLong);
        }
    }
    Ok(())
}

/// Just enough JSON: objects, arrays, strings, unsigned integers; everything else can only be
/// skipped.
struct Scanner<'a> {
    s: &'a [u8],
    i: usize,
}

const MAX_DEPTH: u8 = 6;

impl<'a> Scanner<'a> {
    fn err<T>(&self) -> Result<T, ManifestError> {
        Err(ManifestError::Syntax(self.i))
    }

    fn ws(&mut self) {
        while matches!(self.s.get(self.i), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.i += 1;
        }
    }

    fn eat(&mut self, c: u8) -> Result<(), ManifestError> {
        self.ws();
        if self.s.get(self.i) == Some(&c) {
            self.i += 1;
            Ok(())
        } else {
            self.err()
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.ws();
        self.s.get(self.i).copied()
    }

    /// A string: the range between the quotes, escapes left as they are.
    fn string(&mut self) -> Result<(usize, usize), ManifestError> {
        self.eat(b'"')?;
        let start = self.i;
        loop {
            match self.s.get(self.i) {
                Some(b'"') => break,
                Some(b'\\') => self.i += 2,
                Some(c) if *c >= 0x20 => self.i += 1,
                _ => return self.err(),
            }
        }
        self.i += 1;
        Ok((start, self.i - 1))
    }

    /// A string without escapes, as text.
    fn text(&mut self) -> Result<&'a str, ManifestError> {
        let (start, end) = self.string()?;
        let raw = &self.s[start..end];
        match core::str::from_utf8(raw) {
            Ok(t) if !raw.contains(&b'\\') => Ok(t),
            _ => Err(ManifestError::Syntax(start)),
        }
    }

    fn number(&mut self) -> Result<u64, ManifestError> {
        self.ws();
        let start = self.i;
        let mut v = 0u64;
        while let Some(c @ b'0'..=b'9') = self.s.get(self.i) {
            v = v
                .checked_mul(10)
                .and_then(|v| v.checked_add((c - b'0') as u64))
                .ok_or(ManifestError::Syntax(start))?;
            self.i += 1;
        }
        if self.i == start || matches!(self.s.get(self.i), Some(b'.' | b'e' | b'E')) {
            return self.err();
        }
        Ok(v)
    }

    /// The next member of an object: its key, with the scanner at the value. `first` must
    /// be true for the first call (which also consumes the opening brace). `None` at the end.
    fn member(&mut self, first: &mut bool) -> Result<Option<&'a [u8]>, ManifestError> {
        if !self.next(first, b'{', b'}')? {
            return Ok(None);
        }
        let (start, end) = self.string()?;
        self.eat(b':')?;
        let s: &'a [u8] = self.s;
        Ok(Some(&s[start..end]))
    }

    /// Move to the next element of an array; `false` at the end.
    fn item(&mut self, first: &mut bool) -> Result<bool, ManifestError> {
        self.next(first, b'[', b']')
    }

    fn next(&mut self, first: &mut bool, open: u8, close: u8) -> Result<bool, ManifestError> {
        if *first {
            *first = false;
            self.eat(open)?;
            if self.peek() == Some(close) {
                self.i += 1;
                return Ok(false);
            }
            return Ok(true);
        }
        match self.peek() {
            Some(b',') => {
                self.i += 1;
                Ok(true)
            }
            Some(c) if c == close => {
                self.i += 1;
                Ok(false)
            }
            _ => self.err(),
        }
    }

    /// Skip any value.
    fn skip(&mut self, depth: u8) -> Result<(), ManifestError> {
        if depth > MAX_DEPTH {
            return self.err();
        }
        let mut first = true;
        match self.peek() {
            Some(b'"') => self.string().map(|_| ()),
            Some(b'{') => {
                while self.member(&mut first)?.is_some() {
                    self.skip(depth + 1)?;
                }
                Ok(())
            }
            Some(b'[') => {
                while self.item(&mut first)? {
                    self.skip(depth + 1)?;
                }
                Ok(())
            }
            Some(b't' | b'f' | b'n' | b'-' | b'0'..=b'9') => {
                let start = self.i;
                while matches!(
                    self.s.get(self.i),
                    Some(b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'+' | b'.')
                ) {
                    self.i += 1;
                }
                let word = &self.s[start..self.i];
                let literal = matches!(word, b"true" | b"false" | b"null");
                let number = word[0] == b'-' || word[0].is_ascii_digit();
                if literal || number {
                    Ok(())
                } else {
                    Err(ManifestError::Syntax(start))
                }
            }
            _ => self.err(),
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::format;
    use std::string::String;

    fn me(running: Version) -> Identity {
        Identity {
            image: BoardId::new("core2-v13").unwrap(),
            board: BoardId::new("core2-v11").unwrap(),
            chip_id: 0,
            running,
        }
    }

    fn entry(version: &str, extra: &str) -> String {
        let n = Version::parse(version).unwrap().numbers();
        format!(
            r#"{{"version":"{version}","url":"core2-v13-{version}.gbfw","size":{},"sha256":"{}"{extra}}}"#,
            1000 + n,
            format!("{:08x}", n).repeat(8)
        )
    }

    fn manifest(entries: &[String]) -> String {
        format!(
            "{{\n \"format\": 1,\n \"board\": \"core2-v13\",\n \"generated\": {{\"by\": [\"fwpack\", 1, true, null, -2.5e3]}},\n \"releases\": [{}]\n}}\n",
            entries.join(",\n  ")
        )
    }

    fn pick(json: &str, running: Version, origin: Origin) -> Option<Version> {
        let id = me(running);
        choose(
            json.as_bytes(),
            &Chooser {
                me: &id,
                origin,
                device_id: b"dev",
                skip_sha8: None,
                skip_version: None,
            },
        )
        .unwrap()
        .map(|r| r.version)
    }

    const V: fn(u8, u8, u16) -> Version = Version::new;

    #[test]
    fn only_releases_for_this_board() {
        // this image's next release without the station's board, which moved to another image
        let m = manifest(&[
            entry("1.6.0", r#","boards":["core2-v13"]"#),
            entry("1.5.0", r#", "boards" : [ "core2-v10", "core2-v11" ]"#),
            entry("1.7.0", r#","boards":[]"#),
        ]);
        for origin in [Origin::Auto, Origin::Owner] {
            assert_eq!(pick(&m, V(1, 0, 0), origin), Some(V(1, 5, 0)));
        }
        assert_eq!(pick(&m, V(1, 5, 0), Origin::Auto), None);
        // (a part of an id is not the id)
        let m = manifest(&[entry("1.6.0", r#","boards":["core2-v1","core2-v110"]"#)]);
        assert_eq!(pick(&m, V(1, 0, 0), Origin::Owner), None);
    }

    #[test]
    fn automatic_only_moves_forward() {
        let m = manifest(&[entry("1.2.0", ""), entry("1.4.0", ""), entry("1.3.0", "")]);
        assert_eq!(pick(&m, V(1, 0, 0), Origin::Auto), Some(V(1, 4, 0)));
        assert_eq!(pick(&m, V(1, 3, 0), Origin::Auto), Some(V(1, 4, 0)));
        assert_eq!(pick(&m, V(1, 4, 0), Origin::Auto), None);
        assert_eq!(pick(&m, V(2, 0, 0), Origin::Auto), None);
        // by hand the newest is offered whatever is running: re-install or downgrade
        assert_eq!(pick(&m, V(1, 4, 0), Origin::Owner), Some(V(1, 4, 0)));
        assert_eq!(pick(&m, V(2, 0, 0), Origin::Owner), Some(V(1, 4, 0)));
        assert_eq!(pick(&manifest(&[]), V(1, 0, 0), Origin::Owner), None);
    }

    #[test]
    fn candidates_order_before_their_release() {
        let p = |t: &str| Version::parse(t).unwrap();
        let rc = manifest(&[entry("1.5.0-rc.2", "")]);
        // rc -> rc, release -> next candidate
        assert_eq!(
            pick(&rc, p("1.5.0-rc.1"), Origin::Auto),
            Some(p("1.5.0-rc.2"))
        );
        assert_eq!(pick(&rc, V(1, 4, 0), Origin::Auto), Some(p("1.5.0-rc.2")));
        assert_eq!(pick(&rc, p("1.5.0-rc.2"), Origin::Auto), None);
        // never down: not from the release, not from a later candidate
        assert_eq!(pick(&rc, V(1, 5, 0), Origin::Auto), None);
        assert_eq!(pick(&rc, p("1.5.0-rc.10"), Origin::Auto), None);
        // rc -> release; an older release is no step back for the automatic check
        let stable = manifest(&[entry("1.4.0", ""), entry("1.5.0", "")]);
        assert_eq!(
            pick(&stable, p("1.5.0-rc.3"), Origin::Auto),
            Some(V(1, 5, 0))
        );
        let stable = manifest(&[entry("1.4.0", "")]);
        assert_eq!(pick(&stable, p("1.5.0-rc.3"), Origin::Auto), None);
        // the newest of a mixed list, as semver orders it
        let mixed = manifest(&[
            entry("1.5.0", ""),
            entry("1.5.0-rc.9", ""),
            entry("1.5.0-rc.10", ""),
        ]);
        assert_eq!(pick(&mixed, V(1, 0, 0), Origin::Owner), Some(V(1, 5, 0)));
        // a development build takes the release of its numbers
        assert_eq!(
            pick(&stable, p("1.4.0-g1a2b3c4"), Origin::Auto),
            Some(V(1, 4, 0))
        );
    }

    #[test]
    fn fields_are_read() {
        let m = manifest(&[entry(
            "1.4.0",
            r#","min_from":"1.2.0","rollout":100,"notes":"x \" y""#,
        )]);
        let id = me(V(1, 2, 0));
        let r = choose(
            m.as_bytes(),
            &Chooser {
                me: &id,
                origin: Origin::Auto,
                device_id: b"",
                skip_sha8: None,
                skip_version: None,
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(r.version, V(1, 4, 0));
        assert_eq!(r.min_from, V(1, 2, 0));
        assert_eq!(r.size, 1000 + V(1, 4, 0).numbers());
        assert_eq!(r.sha256[..4], V(1, 4, 0).numbers().to_be_bytes());
        assert_eq!(r.url.as_str(), "core2-v13-1.4.0.gbfw");
        assert_eq!(r.rollout, 100);
    }

    #[test]
    fn stepping_stone() {
        let m = manifest(&[entry("1.2.0", ""), entry("2.0.0", r#","min_from":"1.2.0""#)]);
        assert_eq!(pick(&m, V(1, 0, 0), Origin::Auto), Some(V(1, 2, 0)));
        assert_eq!(pick(&m, V(1, 2, 0), Origin::Auto), Some(V(2, 0, 0)));
        assert_eq!(pick(&m, V(1, 0, 0), Origin::Owner), Some(V(1, 2, 0)));
    }

    #[test]
    fn rollout_and_skip() {
        let m = manifest(&[entry("1.1.0", ""), entry("1.2.0", r#","rollout":30"#)]);
        let id = me(V(1, 0, 0));
        let sha = {
            let n = V(1, 2, 0).numbers();
            let mut s = [0u8; 32];
            for c in s.chunks_mut(4) {
                c.copy_from_slice(&n.to_be_bytes());
            }
            s
        };
        let mut got_new = 0;
        for dev in 0..1000u32 {
            let device_id = dev.to_le_bytes();
            let c = Chooser {
                me: &id,
                origin: Origin::Auto,
                device_id: &device_id,
                skip_sha8: None,
                skip_version: None,
            };
            let v = choose(m.as_bytes(), &c).unwrap().unwrap().version;
            let inside = rollout_bucket(&device_id, &sha) < 30;
            assert_eq!(v == V(1, 2, 0), inside);
            got_new += inside as u32;
            // "Check now" ignores the rollout
            let c = Chooser {
                origin: Origin::Owner,
                ..c
            };
            assert_eq!(
                choose(m.as_bytes(), &c).unwrap().unwrap().version,
                V(1, 2, 0)
            );
        }
        assert!((240..360).contains(&got_new), "{got_new} of 1000 at 30 %");
        // rollout 0 = nobody automatically; the image that failed is not offered again
        let m0 = manifest(&[entry("1.2.0", r#","rollout":0"#)]);
        assert_eq!(pick(&m0, V(1, 0, 0), Origin::Auto), None);
        let c = Chooser {
            me: &id,
            origin: Origin::Auto,
            device_id: b"x",
            skip_sha8: Some([
                sha[0], sha[1], sha[2], sha[3], sha[4], sha[5], sha[6], sha[7],
            ]),
            skip_version: None,
        };
        let m1 = manifest(&[entry("1.1.0", ""), entry("1.2.0", "")]);
        assert_eq!(
            choose(m1.as_bytes(), &c).unwrap().unwrap().version,
            V(1, 1, 0)
        );
    }

    #[test]
    fn refusals() {
        let id = me(V(1, 0, 0));
        let c = Chooser {
            me: &id,
            origin: Origin::Auto,
            device_id: b"",
            skip_sha8: None,
            skip_version: None,
        };
        let run = |text: &str| choose(text.as_bytes(), &c);
        assert_eq!(
            run(r#"{"format":2,"releases":[]}"#),
            Err(ManifestError::UnsupportedFormat)
        );
        assert_eq!(
            run(r#"{"format":1,"board":"epaper-1in54-v2","releases":[]}"#),
            Err(ManifestError::WrongImage)
        );
        let good = entry("1.1.0", "");
        for (broken, what) in [
            (good.replace("\"version\":\"1.1.0\",", ""), "no version"),
            (
                good.replace("1.1.0\",\"url", "one.1\",\"url"),
                "bad version",
            ),
            (good.replace("\"size\":", "\"sighs\":"), "no size"),
            (good.replace("0101", "01g1"), "bad hex"),
            (good.replace("01010000", "010100"), "short hash"),
            (good.replace("core2-v13-1.1.0.gbfw", ""), "empty url"),
            (good.replace('}', ",\"rollout\":101}"), "rollout"),
        ] {
            assert_eq!(
                run(&manifest(core::slice::from_ref(&broken))),
                Err(ManifestError::BadRelease(0)),
                "{what}: {broken}"
            );
        }
        let long = good.replace("core2-v13", &"x".repeat(300));
        assert_eq!(run(&manifest(&[long])), Err(ManifestError::UrlTooLong));
        // syntax errors, wherever the text is cut or damaged: an error, never a panic
        let m = manifest(&[entry("1.1.0", ""), entry("1.2.0", "")]);
        for cut in 0..m.trim_end().len() {
            assert!(run(&m[..cut]).is_err(), "cut at {cut}");
        }
        for (i, _) in m.char_indices() {
            let mut bad = m.clone().into_bytes();
            for c in [b'"', b'{', b'}', b'\\', b',', 0u8] {
                bad[i] = c;
                let _ = choose(&bad, &c_for(&id));
            }
        }
        assert!(run(&format!("{m} x")).is_err(), "trailing garbage");
        assert!(run("[]").is_err());
        let deep = format!("{{\"a\":{}1{}}}", "[".repeat(40), "]".repeat(40));
        assert!(run(&deep).is_err(), "nesting is bounded");
    }

    fn c_for(id: &Identity) -> Chooser<'_> {
        Chooser {
            me: id,
            origin: Origin::Owner,
            device_id: b"",
            skip_sha8: None,
            skip_version: None,
        }
    }

    #[test]
    fn urls() {
        let base = "https://microstation.example/fw/core2-v13/manifest.json";
        let r = |reference| Url::resolve(base, reference).unwrap();
        assert_eq!(
            r("core2-v13-1.4.0.gbfw").as_str(),
            "https://microstation.example/fw/core2-v13/core2-v13-1.4.0.gbfw"
        );
        assert_eq!(
            r("/x/y.gbfw").as_str(),
            "https://microstation.example/x/y.gbfw"
        );
        assert_eq!(
            r("https://cdn.example/a.gbfw").as_str(),
            "https://cdn.example/a.gbfw"
        );
        assert_eq!(
            Url::resolve("https://host/manifest.json?token=1/2", "p.gbfw")
                .unwrap()
                .as_str(),
            "https://host/p.gbfw"
        );
        assert_eq!(
            Url::resolve("http://host", "p.gbfw").unwrap().as_str(),
            "http://host/p.gbfw"
        );
        assert_eq!(
            Url::resolve("https://host?q=1", "p.gbfw").unwrap().as_str(),
            "https://host/p.gbfw"
        );
        assert_eq!(
            Url::resolve(base, "//cdn.example/a.gbfw").unwrap().as_str(),
            "https://cdn.example/a.gbfw"
        );
        assert!(Url::resolve("no-scheme", "p.gbfw").is_none());
        assert!(Url::resolve(base, &"p".repeat(300)).is_none());
        assert!(Url::new("has space").is_none());
        // escaped slashes as some JSON writers produce them
        let m = manifest(&[entry("1.1.0", "").replace(
            "core2-v13-1.1.0.gbfw",
            "https:\\/\\/cdn.example\\/a\\u002db.gbfw",
        )]);
        let id = me(V(1, 0, 0));
        let got = choose(m.as_bytes(), &c_for(&id)).unwrap().unwrap();
        assert_eq!(got.url.as_str(), "https://cdn.example/a-b.gbfw");
    }
}
