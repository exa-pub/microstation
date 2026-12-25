//! The update manifest: one small JSON file per release, `manifest.json` next to the packages. Every
//! station reads the same file and looks for its **board** in it; which image that board runs is
//! what the file says, and may change from release to release.
//!
//! ```json
//! {
//!   "format": 1,
//!   "releases": [
//!     { "image": "s3-compact", "boards": ["sticks3", "atk-s3-box"], "version": "1.4.0",
//!       "url": "s3-compact-1.4.0.gbfw", "size": 3145932, "sha256": "9f2c...",
//!       "min_from": "1.2.0", "rollout": 25, "notes": "..." }
//!   ]
//! }
//! ```
//!
//! * `boards`: whom the release is for. A station on no list is offered nothing.
//! * `image`: the image in the package, which the package's header must name too.
//! * `url`: absolute, or relative to the manifest's own URL.
//! * `size`: length of the package file. `sha256`: of the application image inside (the same
//!   value as in the package header). The station compares both with the package it gets.
//! * `min_from` (optional): releases that cannot be installed over older versions.
//! * `rollout` (optional, 0..=100, default 100): share of stations the *automatic* check
//!   offers this release to, see [`rollout_bucket`].
//! * Unknown keys are ignored. A release for other boards may look as it likes, and one for this
//!   board too beside one that the station understands: so the file can grow. A `format` above 1 is refused by every station in the field: a change they cannot
//!   read needs another file name beside this one.
//!
//! The manifest is trusted as far as the HTTPS connection it came over is (see README,
//! "Threat model"). It is read as it arrives, a buffer at a time ([`Reader`]): its length is bounded by
//! [`MAX_LEN`], not by memory.

use core::fmt;

use crate::Version;
use crate::crc::{crc32, rom_crc32_le};
use crate::package::{BoardId, Identity, Origin};

pub const MANIFEST_FORMAT: u32 = 1;
/// Longest manifest: a file that never ends must not keep the updater for ever.
pub const MAX_LEN: usize = 256 * 1024;
/// Longest URL (after resolving against the manifest's).
pub const MAX_URL: usize = 255;

/// Why a manifest was not used.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ManifestError {
    /// Not the JSON this module understands (byte offset of the problem).
    Syntax(usize),
    /// `format` is newer than this firmware.
    UnsupportedFormat,
    /// The board's release lacks a field or has an unusable value (index of the release).
    BadRelease(usize),
    /// A URL longer than [`MAX_URL`].
    UrlTooLong,
    /// Longer than [`MAX_LEN`].
    TooLarge,
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ManifestError::Syntax(at) => write!(f, "update manifest is not valid (byte {at})"),
            ManifestError::UnsupportedFormat => {
                f.write_str("update manifest needs a newer firmware")
            }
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
    /// The image in the package.
    pub image: BoardId,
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
    fn eligible(&self, r: &Release) -> bool {
        if r.min_from > self.me.running {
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

/// Reads a manifest piece by piece and chooses the release to install: the highest version for this
/// board that the station may install.
///
/// * [`Origin::Auto`]: only versions above the running one, inside the rollout, not the
///   skipped image.
/// * [`Origin::Owner`]: the highest version installable from here, even if it is the running
///   one or older (the caller decides what to tell the user, [`crate::Relation`]).
pub struct Reader<'a> {
    chooser: Chooser<'a>,
    json: Json,
    /// The key whose value comes, of the file and of a release.
    section: Section,
    field: Field,
    index: usize,
    entry: Entry,
    /// A release for the board was understood; else why the first one was not.
    understood: bool,
    bad: Option<ManifestError>,
    best: Option<Release>,
}

/// The file's keys that matter.
#[derive(Clone, Copy, PartialEq)]
enum Section {
    Other,
    Format,
    Releases,
}

/// A release's.
#[derive(Clone, Copy, PartialEq)]
enum Field {
    Other,
    Image,
    Boards,
    Version,
    MinFrom,
    Size,
    Sha256,
    Url,
    Rollout,
}

/// A release as far as it was read.
struct Entry {
    release: Release,
    for_me: bool,
    have_hash: bool,
    /// The first unusable value.
    bad: Option<ManifestError>,
}

impl Entry {
    const fn new() -> Entry {
        Entry {
            release: Release {
                image: BoardId([0; 16]),
                version: Version::NONE,
                min_from: Version::NONE,
                size: 0,
                sha256: [0; 32],
                url: Url::empty(),
                rollout: 100,
            },
            for_me: false,
            have_hash: false,
            bad: None,
        }
    }
}

// where in the file a token is: the depth of what holds it
const FILE: u8 = 1;
const LIST: u8 = 2;
const RELEASE: u8 = 3;
const BOARDS: u8 = 4;

impl<'a> Reader<'a> {
    pub fn new(chooser: Chooser<'a>) -> Reader<'a> {
        Reader {
            chooser,
            json: Json::new(),
            section: Section::Other,
            field: Field::Other,
            index: 0,
            entry: Entry::new(),
            understood: false,
            bad: None,
            best: None,
        }
    }

    /// The next bytes of the file.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(), ManifestError> {
        for &c in bytes {
            if self.json.at == MAX_LEN {
                return Err(ManifestError::TooLarge);
            }
            // (a number's end is the byte after it, which has a meaning of its own)
            loop {
                let (token, taken) = self.json.byte(c)?;
                if let Some(token) = token {
                    self.token(token)?;
                }
                if taken {
                    break;
                }
            }
            self.json.at += 1;
        }
        Ok(())
    }

    /// The file is over. `Ok(None)`: nothing to do.
    pub fn finish(self) -> Result<Option<Release>, ManifestError> {
        match (self.json.state, self.bad) {
            (Expect::End, Some(why)) if !self.understood => Err(why),
            (Expect::End, _) => Ok(self.best),
            _ => Err(ManifestError::Syntax(self.json.at)),
        }
    }

    fn token(&mut self, token: Token) -> Result<(), ManifestError> {
        let at = self.json.depth;
        let wrong = Err(ManifestError::Syntax(self.json.at));
        let text = self.json.text();
        match (at, token) {
            (FILE, Token::Open { object: false }) => return wrong,
            (FILE, Token::Key) => {
                self.section = match text {
                    Some(b"format") => Section::Format,
                    Some(b"releases") => Section::Releases,
                    _ => Section::Other,
                }
            }
            (FILE, Token::Word) if self.section == Section::Format => match number(text) {
                Some(n) if n <= MANIFEST_FORMAT => {}
                Some(_) => return Err(ManifestError::UnsupportedFormat),
                None => return wrong,
            },
            (FILE, Token::Text | Token::Word) if self.section != Section::Other => return wrong,
            _ if self.section != Section::Releases => {}
            (LIST, Token::Open { object: true }) | (RELEASE, Token::Open { object: false }) => {
                return wrong;
            }
            (RELEASE, Token::Open { object: true }) => self.entry = Entry::new(),
            (RELEASE, Token::Key) => {
                self.field = match text {
                    Some(b"image") => Field::Image,
                    Some(b"boards") => Field::Boards,
                    Some(b"version") => Field::Version,
                    Some(b"min_from") => Field::MinFrom,
                    Some(b"size") => Field::Size,
                    Some(b"sha256") => Field::Sha256,
                    Some(b"url") => Field::Url,
                    Some(b"rollout") => Field::Rollout,
                    _ => Field::Other,
                }
            }
            (RELEASE, Token::Text | Token::Word) => {
                if self.value(token == Token::Text).is_none() {
                    let why = match self.field {
                        Field::Url if self.json.unusable => ManifestError::UrlTooLong,
                        _ => ManifestError::BadRelease(self.index),
                    };
                    self.entry.bad.get_or_insert(why);
                }
            }
            (BOARDS, Token::Text) if self.field == Field::Boards => {
                self.entry.for_me |= text == Some(self.chooser.me.board.as_str().as_bytes());
            }
            // the end of a release
            (LIST, Token::Close) => {
                let e = &self.entry;
                let r = &e.release;
                let whole = r.image.0[0] != 0
                    && !r.version.is_none()
                    && r.size != 0
                    && e.have_hash
                    && !r.url.as_str().is_empty();
                match e.bad {
                    _ if !e.for_me => {}
                    None if whole => {
                        self.understood = true;
                        let better = self.best.as_ref().is_none_or(|b| r.version > b.version);
                        if better && self.chooser.eligible(r) {
                            self.best = Some(*r);
                        }
                    }
                    why => {
                        let why = why.unwrap_or(ManifestError::BadRelease(self.index));
                        self.bad.get_or_insert(why);
                    }
                }
                self.index += 1;
            }
            _ => {}
        }
        Ok(())
    }

    /// A release's value, as text or as a bare word (a number). `None`: unusable.
    fn value(&mut self, quoted: bool) -> Option<()> {
        let r = &mut self.entry.release;
        let wants_text = !matches!(self.field, Field::Size | Field::Rollout);
        if self.field == Field::Other {
            return Some(());
        }
        if quoted != wants_text {
            return None;
        }
        let bytes = self.json.text()?;
        let text = core::str::from_utf8(bytes).ok()?;
        match self.field {
            Field::Image => r.image = BoardId::new(text)?,
            Field::Version => r.version = Version::parse(text)?,
            Field::MinFrom => r.min_from = Version::parse(text)?,
            Field::Url => r.url = Url::new(text)?,
            Field::Size => r.size = number(Some(bytes))?,
            Field::Rollout => r.rollout = number(Some(bytes)).filter(|n| *n <= 100)? as u8,
            Field::Sha256 => {
                if bytes.len() != 64 {
                    return None;
                }
                for (o, pair) in r.sha256.iter_mut().zip(bytes.chunks(2)) {
                    *o = hex_digit(pair[0])? << 4 | hex_digit(pair[1])?;
                }
                self.entry.have_hash = true;
            }
            Field::Boards => return None, // (not a list)
            Field::Other => {}
        }
        Some(())
    }
}

/// The whole manifest at once ([`Reader`]).
pub fn choose(json: &[u8], chooser: &Chooser<'_>) -> Result<Option<Release>, ManifestError> {
    let mut reader = Reader::new(*chooser);
    reader.feed(json)?;
    reader.finish()
}

fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// An unsigned integer.
fn number(text: Option<&[u8]>) -> Option<u32> {
    let text = text.filter(|t| !t.is_empty())?;
    text.iter().try_fold(0u32, |n, &c| {
        if !c.is_ascii_digit() {
            return None;
        }
        n.checked_mul(10)?.checked_add((c - b'0') as u32)
    })
}

const MAX_DEPTH: u8 = 8;

/// JSON as it arrives, byte by byte: enough to follow the structure of any file and to hand out
/// its short texts.
struct Json {
    /// Bytes taken.
    at: usize,
    state: Expect,
    /// How many objects and lists are open; for each a bit, set for an object.
    depth: u8,
    objects: u16,
    /// The text or word being read, decoded.
    text: [u8; MAX_URL],
    len: usize,
    /// It is longer than that, or has a character that is not ASCII in an escape.
    unusable: bool,
}

/// What may come next.
#[derive(Clone, Copy, PartialEq)]
enum Expect {
    Value,
    /// A value, or the end of the list.
    Item,
    Key,
    /// A key, or the end of the object.
    FirstKey,
    Colon,
    /// A comma, or the end of what is open.
    Comma,
    Text {
        key: bool,
    },
    Escape {
        key: bool,
    },
    Hex {
        key: bool,
        left: u8,
        value: u16,
    },
    Word,
    End,
}

/// What was read; the words are in [`Json::text`].
#[derive(Clone, Copy, PartialEq)]
enum Token {
    Open {
        object: bool,
    },
    /// (the depth is the outer one's again)
    Close,
    Key,
    Text,
    /// A number, `true`, `false` or `null`.
    Word,
}

impl Json {
    const fn new() -> Json {
        Json {
            at: 0,
            state: Expect::Value,
            depth: 0,
            objects: 0,
            text: [0; MAX_URL],
            len: 0,
            unusable: false,
        }
    }

    /// The last text or word; `None`: too long, or not ASCII.
    fn text(&self) -> Option<&[u8]> {
        (!self.unusable).then_some(&self.text[..self.len])
    }

    fn start(&mut self, state: Expect) {
        (self.len, self.unusable, self.state) = (0, false, state);
    }

    fn push(&mut self, c: u8) {
        match self.text.get_mut(self.len) {
            Some(b) => (*b, self.len) = (c, self.len + 1),
            None => self.unusable = true,
        }
    }

    /// One byte: the token it ends, and whether it was used up (else it is to be given again).
    fn byte(&mut self, c: u8) -> Result<(Option<Token>, bool), ManifestError> {
        let wrong = Err(ManifestError::Syntax(self.at));
        let after = |depth: u8| {
            if depth == 0 {
                Expect::End
            } else {
                Expect::Comma
            }
        };
        match self.state {
            Expect::Text { key } => match c {
                b'"' => {
                    self.state = if key {
                        Expect::Colon
                    } else {
                        after(self.depth)
                    };
                    return Ok((Some(if key { Token::Key } else { Token::Text }), true));
                }
                b'\\' => self.state = Expect::Escape { key },
                0..=0x1F => return wrong,
                _ => self.push(c),
            },
            Expect::Escape { key } => {
                self.state = Expect::Text { key };
                match c {
                    b'"' | b'\\' | b'/' => self.push(c),
                    b'b' | b'f' | b'n' | b'r' | b't' => self.push(b' '),
                    b'u' => {
                        self.state = Expect::Hex {
                            key,
                            left: 4,
                            value: 0,
                        }
                    }
                    _ => return wrong,
                }
            }
            Expect::Hex { key, left, value } => {
                let Some(digit) = hex_digit(c) else {
                    return wrong;
                };
                let value = value << 4 | digit as u16;
                self.state = match left {
                    1 => Expect::Text { key },
                    _ => Expect::Hex {
                        key,
                        left: left - 1,
                        value,
                    },
                };
                if left == 1 {
                    match value {
                        0x20..=0x7E => self.push(value as u8),
                        _ => self.unusable = true,
                    }
                }
            }
            Expect::Word => match c {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'+' | b'.' => self.push(c),
                _ => {
                    let word = &self.text[..self.len];
                    let known = matches!(word, b"true" | b"false" | b"null");
                    if !known && word[0] != b'-' && !word[0].is_ascii_digit() {
                        return wrong;
                    }
                    self.state = after(self.depth);
                    return Ok((Some(Token::Word), false));
                }
            },
            _ if matches!(c, b' ' | b'\n' | b'\r' | b'\t') => {}
            Expect::Value | Expect::Item if c != b']' || self.state == Expect::Value => match c {
                b'"' => self.start(Expect::Text { key: false }),
                b'{' | b'[' => {
                    if self.depth == MAX_DEPTH {
                        return wrong;
                    }
                    let object = c == b'{';
                    self.depth += 1;
                    self.objects = self.objects << 1 | object as u16;
                    self.state = if object {
                        Expect::FirstKey
                    } else {
                        Expect::Item
                    };
                    return Ok((Some(Token::Open { object }), true));
                }
                b'a'..=b'z' | b'0'..=b'9' | b'-' => {
                    self.start(Expect::Word);
                    self.push(c);
                }
                _ => return wrong,
            },
            Expect::Key | Expect::FirstKey if c == b'"' => self.start(Expect::Text { key: true }),
            Expect::Colon if c == b':' => self.state = Expect::Value,
            Expect::Comma if c == b',' => {
                self.state = if self.objects & 1 == 1 {
                    Expect::Key
                } else {
                    Expect::Value
                }
            }
            Expect::Comma | Expect::Item | Expect::FirstKey
                if c == if self.objects & 1 == 1 { b'}' } else { b']' } =>
            {
                self.depth -= 1;
                self.objects >>= 1;
                self.state = after(self.depth);
                return Ok((Some(Token::Close), true));
            }
            _ => return wrong,
        }
        Ok((None, true))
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
            board: BoardId::new("core2-v11").unwrap(),
            chip_id: 0,
            running,
        }
    }

    fn entry(version: &str, extra: &str) -> String {
        entry_for(r#""core2-v10","core2-v11""#, version, extra)
    }

    fn entry_for(boards: &str, version: &str, extra: &str) -> String {
        let n = Version::parse(version).unwrap().numbers();
        format!(
            r#"{{"image":"core2","boards":[{boards}],"version":"{version}","url":"core2-{version}.gbfw","size":{},"sha256":"{}"{extra}}}"#,
            1000 + n,
            format!("{:08x}", n).repeat(8)
        )
    }

    fn manifest(entries: &[String]) -> String {
        format!(
            "{{\n \"format\": 1,\n \"generated\": {{\"by\": [\"fwpack\", 1, true, null, -2.5e3]}},\n \"releases\": [{}]\n}}\n",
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
    fn the_board_picks_the_release_not_the_image() {
        // the board's release, whatever its image is called and wherever it is in the file
        let m = manifest(&[
            entry_for(r#""sticks3","core2-v1","core2-v110""#, "1.7.0", ""),
            entry_for(r#" "core2-v10" , "core2-v11" "#, "1.5.0", "")
                .replace("\"core2\"", "\"esp32-new\""),
            entry_for("", "1.8.0", ""),
        ]);
        let id = me(V(1, 0, 0));
        let r = choose(m.as_bytes(), &c_for(&id)).unwrap().unwrap();
        assert_eq!((r.version, r.image.as_str()), (V(1, 5, 0), "esp32-new"));
        assert_eq!(pick(&m, V(1, 5, 0), Origin::Auto), None);
        // in no list, or no list at all: nothing, for anybody who asks
        let without = [
            entry_for(r#""core2-v13""#, "1.6.0", ""),
            entry("1.9.0", "").replace("boards", "plates"),
        ];
        for origin in [Origin::Auto, Origin::Owner, Origin::Bot] {
            assert_eq!(pick(&manifest(&without), V(1, 0, 0), origin), None);
        }
        // a release for others may be of a kind this firmware does not know
        let strange = r#"{"boards":["sticks4"],"version":{"major":2},"size":"big","url":7,"parts":[[1],{"a":{"b":[]}}]}"#;
        let m = manifest(&[strange.into(), entry("1.5.0", "")]);
        assert_eq!(pick(&m, V(1, 0, 0), Origin::Auto), Some(V(1, 5, 0)));
        // and one for this board, beside one it knows; alone it is an error, not "up to date"
        let strange = strange.replace("sticks4", "core2-v11");
        let m = manifest(&[strange.clone(), entry("1.5.0", ""), strange.clone()]);
        assert_eq!(pick(&m, V(1, 0, 0), Origin::Auto), Some(V(1, 5, 0)));
        assert_eq!(pick(&m, V(1, 5, 0), Origin::Auto), None);
        assert_eq!(
            choose(
                manifest(&[entry_for("", "1.5.0", ""), strange]).as_bytes(),
                &c_for(&id)
            ),
            Err(ManifestError::BadRelease(1))
        );
    }

    #[test]
    fn it_is_read_in_pieces_of_any_size() {
        // many boards and long notes: far more than a buffer
        let others: String = (0..400).map(|i| format!("\"board-{i}\",")).collect();
        let notes = format!(r#","notes":"{} \u00e9\n""#, "words ".repeat(1000));
        let m = manifest(&[
            entry_for(&format!("{others}\"x\""), "1.6.0", &notes),
            entry_for(&format!("{others}\"core2-v11\""), "1.5.0", &notes),
        ]);
        assert!(m.len() > 5 * crate::install::PAGE);
        let id = me(V(1, 0, 0));
        for piece in [1, 7, 4096, m.len()] {
            let mut r = Reader::new(c_for(&id));
            for bytes in m.as_bytes().chunks(piece) {
                r.feed(bytes).unwrap();
            }
            assert_eq!(r.finish().unwrap().unwrap().version, V(1, 5, 0));
        }
        let mut r = Reader::new(c_for(&id));
        assert_eq!(
            r.feed(&std::vec![b' '; MAX_LEN + 1]),
            Err(ManifestError::TooLarge)
        );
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
        assert_eq!(r.url.as_str(), "core2-1.4.0.gbfw");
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
            (good.replace("core2-1.1.0.gbfw", ""), "empty url"),
            (good.replace("\"image\":\"core2\",", ""), "no image"),
            (good.replace("\"core2\"", "\"Core 2\""), "bad image"),
            (good.replace('}', ",\"rollout\":101}"), "rollout"),
        ] {
            assert_eq!(
                run(&manifest(core::slice::from_ref(&broken))),
                Err(ManifestError::BadRelease(0)),
                "{what}: {broken}"
            );
        }
        let long = good.replace("core2-1", &"x".repeat(300));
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
            "core2-1.1.0.gbfw",
            "https:\\/\\/cdn.example\\/a\\u002db.gbfw",
        )]);
        let id = me(V(1, 0, 0));
        let got = choose(m.as_bytes(), &c_for(&id)).unwrap().unwrap();
        assert_eq!(got.url.as_str(), "https://cdn.example/a-b.gbfw");
    }
}
