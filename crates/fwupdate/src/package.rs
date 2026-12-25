//! The firmware package: a 128-byte header, a trailer of extension records (today the image's boards),
//! then the application image exactly as the second-stage bootloader expects it in an app slot.
//!
//! ```text
//! offset size  field
//!   0     4    magic "GBFW"
//!   4     2    format = 1
//!   6     2    header length = 128
//!   8     1    compression: 0 = stored (the only value accepted today)
//!   9     3    reserved, 0
//!  12     4    trailer length T (at most 65536): T bytes of extension records between header and
//!              image, which readers before v0.6.0 skip
//!  16    16    image id, ASCII, NUL padded ("s3-compact"; the board's, "core2-v13", for the
//!              stations from when each board had its own image)
//!  32     4    version (major << 24 | minor << 16 | patch)
//!  36     4    minimum version this package may be installed from (0 = any)
//!  40     4    image length in bytes
//!  44     1    the version's pre-release, !rank (0 = a release; `crate::Version`)
//!  45     1    the same of the minimum version
//!  46     2    reserved, 0
//!  48    32    SHA-256 of the image
//!  80    32    build tag, ASCII, NUL padded (shown to the user; not interpreted)
//! 112    12    reserved, 0
//! 124     4    CRC-32 (zlib) of bytes 0..124
//! 128     T    trailer: records of a 2-byte tag, a 2-byte length and the data; 1 = the boards the
//!              image holds, their ids with a space between. Unknown tags are skipped
//! 128+T   L    image
//! ```
//! All integers little-endian. The header checksum catches a truncated or damaged header and a
//! file that is not a package before anything is erased; the SHA-256 is checked over what was
//! written to the slot before the slot is activated. **Neither is a signature**: anyone can
//! build a package (`docs/decisions/firmware-updates.md`).
//!
//! Extension rule: a reader of format 1 may ignore the trailer and requires the reserved header
//! bytes to be zero-or-anything (they are covered by the checksum but not interpreted). A
//! change that old readers must not ignore bumps `format`.

use core::fmt;

use crate::Version;
use crate::crc::crc32;

pub const MAGIC: [u8; 4] = *b"GBFW";
pub const FORMAT: u16 = 1;
pub const HEADER_LEN: usize = 128;
/// Upper bound of the trailer a reader skips.
pub const MAX_TRAILER: u32 = 65536;
/// The trailer's record with the image's boards. Readers look at the trailer's first
/// [`crate::install::PAGE`] bytes: this record comes first.
pub const RECORD_BOARDS: u16 = 1;
/// File name extension the tools use.
pub const EXTENSION: &str = "gbfw";

/// A board's or an image's id: up to 16 ASCII bytes, NUL padded.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct BoardId(pub [u8; 16]);

impl BoardId {
    /// `None` if `name` is empty, longer than 16 bytes or not `[a-z0-9_-]`.
    pub const fn new(name: &str) -> Option<BoardId> {
        let b = name.as_bytes();
        if b.is_empty() || b.len() > 16 {
            return None;
        }
        let mut out = [0u8; 16];
        let mut i = 0;
        while i < b.len() {
            let c = b[i];
            if !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_') {
                return None;
            }
            out[i] = c;
            i += 1;
        }
        Some(BoardId(out))
    }

    pub fn as_str(&self) -> &str {
        tag_str(&self.0)
    }
}

impl fmt::Debug for BoardId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.as_str())
    }
}

impl fmt::Display for BoardId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The printable prefix of a NUL-padded ASCII field.
fn tag_str(bytes: &[u8]) -> &str {
    let end = bytes
        .iter()
        .position(|&b| !(0x20..0x7F).contains(&b))
        .unwrap_or(bytes.len());
    // the prefix is printable ASCII
    core::str::from_utf8(&bytes[..end]).unwrap_or("")
}

/// The parsed package header.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Header {
    /// Which image this is. A station does not compare it with its own: another one may hold its
    /// board by now ([`Holds`]).
    pub image: BoardId,
    pub version: Version,
    /// The package may only be installed over this version or a newer one (`Version::NONE` =
    /// over anything). For releases that need an intermediate step (a data migration).
    pub min_from: Version,
    pub image_len: u32,
    pub sha256: [u8; 32],
    /// Free text for the user (`1.4.0+g12ab34 2026-12-09`), NUL padded.
    pub build: [u8; 32],
    /// Bytes between header and image.
    pub trailer_len: u32,
}

/// Why a header was not accepted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HeaderError {
    /// Fewer than 128 bytes.
    Short,
    /// Not a firmware package.
    BadMagic,
    /// Damaged header.
    BadChecksum,
    /// A package format this firmware does not know (the number).
    UnsupportedFormat(u16),
    /// A compression method this firmware does not know.
    UnsupportedCompression(u8),
    /// Impossible lengths or an unusable image id.
    Malformed,
}

impl fmt::Display for HeaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HeaderError::Short => f.write_str("file too short for a firmware package"),
            HeaderError::BadMagic => f.write_str("not a firmware package"),
            HeaderError::BadChecksum => f.write_str("package header is damaged"),
            HeaderError::UnsupportedFormat(v) => {
                write!(f, "package format {v} is not supported by this firmware")
            }
            HeaderError::UnsupportedCompression(c) => {
                write!(
                    f,
                    "package compression {c} is not supported by this firmware"
                )
            }
            HeaderError::Malformed => f.write_str("package header is malformed"),
        }
    }
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

impl Header {
    /// Parse and check the first 128 bytes of a package.
    pub fn parse(bytes: &[u8]) -> Result<Header, HeaderError> {
        if bytes.len() < HEADER_LEN {
            return Err(HeaderError::Short);
        }
        let b = &bytes[..HEADER_LEN];
        if b[..4] != MAGIC {
            return Err(HeaderError::BadMagic);
        }
        if crc32(&b[..124]) != le32(b, 124) {
            return Err(HeaderError::BadChecksum);
        }
        let format = u16::from_le_bytes([b[4], b[5]]);
        if format != FORMAT {
            return Err(HeaderError::UnsupportedFormat(format));
        }
        if u16::from_le_bytes([b[6], b[7]]) as usize != HEADER_LEN {
            return Err(HeaderError::Malformed);
        }
        if b[8] != 0 {
            return Err(HeaderError::UnsupportedCompression(b[8]));
        }
        let trailer_len = le32(b, 12);
        let image_len = le32(b, 40);
        let mut image = [0u8; 16];
        image.copy_from_slice(&b[16..32]);
        let image = BoardId(image);
        if trailer_len > MAX_TRAILER
            || image_len == 0
            || BoardId::new(image.as_str()) != Some(image)
        {
            return Err(HeaderError::Malformed);
        }
        let mut sha256 = [0u8; 32];
        sha256.copy_from_slice(&b[48..80]);
        let mut build = [0u8; 32];
        build.copy_from_slice(&b[80..112]);
        Ok(Header {
            image,
            version: Version::from_parts(le32(b, 32), !b[44]),
            min_from: Version::from_parts(le32(b, 36), !b[45]),
            image_len,
            sha256,
            build,
            trailer_len,
        })
    }

    /// The 128 header bytes.
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[..4].copy_from_slice(&MAGIC);
        b[4..6].copy_from_slice(&FORMAT.to_le_bytes());
        b[6..8].copy_from_slice(&(HEADER_LEN as u16).to_le_bytes());
        b[12..16].copy_from_slice(&self.trailer_len.to_le_bytes());
        b[16..32].copy_from_slice(&self.image.0);
        b[32..36].copy_from_slice(&self.version.numbers().to_le_bytes());
        b[36..40].copy_from_slice(&self.min_from.numbers().to_le_bytes());
        b[40..44].copy_from_slice(&self.image_len.to_le_bytes());
        // (inverted: a release writes the zero that readers before pre-releases wrote)
        b[44] = !self.version.rank();
        b[45] = !self.min_from.rank();
        b[48..80].copy_from_slice(&self.sha256);
        b[80..112].copy_from_slice(&self.build);
        let crc = crc32(&b[..124]);
        b[124..].copy_from_slice(&crc.to_le_bytes());
        b
    }

    /// Offset of the image in the package file.
    pub fn data_offset(&self) -> u32 {
        HEADER_LEN as u32 + self.trailer_len
    }

    /// Length of the whole package file.
    pub fn package_len(&self) -> u64 {
        self.data_offset() as u64 + self.image_len as u64
    }

    pub fn build_str(&self) -> &str {
        tag_str(&self.build)
    }

    /// A build tag field from text (cut at 32 bytes, non-printable bytes dropped).
    pub fn build_tag(text: &str) -> [u8; 32] {
        let mut out = [0u8; 32];
        let mut n = 0;
        for &c in text.as_bytes() {
            if n == 32 {
                break;
            }
            if (0x20..0x7F).contains(&c) {
                out[n] = c;
                n += 1;
            }
        }
        out
    }
}

/// Who asked for an installation. It decides the version rule and whether the owner is asked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Origin {
    /// The periodic check: only ever moves forward.
    Auto,
    /// The owner, at the device ("Check now", a local console): any version for this board.
    Owner,
    /// A command the bot ran (`fwupdate FILE`): any version for this board, after the
    /// on-device confirmation ([`crate::ConfirmInstall`]).
    Bot,
}

/// How a package's version relates to the running one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Relation {
    Newer,
    Same,
    Older,
}

impl Relation {
    pub fn of(offered: Version, running: Version) -> Relation {
        match offered.cmp(&running) {
            core::cmp::Ordering::Greater => Relation::Newer,
            core::cmp::Ordering::Equal => Relation::Same,
            core::cmp::Ordering::Less => Relation::Older,
        }
    }
}

/// Why a well-formed package is not installed on this station.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refusal {
    /// The image in it (its id) does not hold this board.
    WrongBoard(BoardId),
    /// The image does not fit the application slot (image length, slot length).
    TooLarge(u32, u32),
    /// The automatic path never installs the running version or an older one.
    NotNewer(Version),
    /// The package needs at least this version installed first.
    NeedsStep(Version),
    /// The image inside is not an application image for this chip.
    WrongChip,
    /// The image inside reports this version in its application descriptor, not the
    /// package's (it would be taken for another firmware than it is once it runs).
    Mislabelled(Version),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::WrongBoard(i) => write!(f, "package \"{i}\" is not for this board"),
            Refusal::TooLarge(len, slot) => {
                write!(f, "image of {len} bytes does not fit the {slot}-byte slot")
            }
            Refusal::NotNewer(v) => {
                write!(f, "version {v} is not newer than the running firmware")
            }
            Refusal::NeedsStep(v) => write!(f, "this package needs version {v} or newer first"),
            Refusal::WrongChip => f.write_str("not an application image for this chip"),
            Refusal::Mislabelled(v) => {
                write!(f, "the image inside reports version {v}, not the package's")
            }
        }
    }
}

/// What a station is, for the purpose of accepting packages.
#[derive(Clone, Copy, Debug)]
pub struct Identity {
    pub board: BoardId,
    /// The chip id in the application image header ([`crate::image::CHIP_ESP32`], ...).
    pub chip_id: u16,
    /// Version of the running firmware.
    pub running: Version,
}

/// Is the board in a package's image?
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Holds {
    Yes,
    No,
    /// The package does not list its boards.
    Unsaid,
}

impl Holds {
    /// By the package's trailer (its first page).
    pub fn of(trailer: &[u8], board: &BoardId) -> Holds {
        let mut rest = trailer;
        while let [t0, t1, l0, l1, data @ ..] = rest {
            let len = u16::from_le_bytes([*l0, *l1]) as usize;
            let Some((data, next)) = data.split_at_checked(len) else {
                break;
            };
            if u16::from_le_bytes([*t0, *t1]) == RECORD_BOARDS {
                let mine = board.as_str().as_bytes();
                let listed = data.split(|&c| c == b' ').any(|id| id == mine);
                return if listed { Holds::Yes } else { Holds::No };
            }
            rest = next;
        }
        Holds::Unsaid
    }
}

impl Header {
    /// May the board take this image? The image checks that itself when it starts, and goes back
    /// if not; this spares the station the way there.
    ///
    /// `announced`: the image the manifest names for this board. A package from elsewhere (`None`: a
    /// file) must list the board, or be of the board's own image, as those before v0.6.0 are.
    pub fn check_board(
        &self,
        holds: Holds,
        announced: Option<&BoardId>,
        me: &Identity,
    ) -> Result<(), Refusal> {
        let fits = match (holds, announced) {
            (Holds::Yes, _) => true,
            (Holds::No, _) => false,
            (Holds::Unsaid, Some(_)) => true,
            (Holds::Unsaid, None) => self.image == me.board,
        };
        fits.then_some(()).ok_or(Refusal::WrongBoard(self.image))
    }

    /// The acceptance rule for the rest, applied before the first byte is erased.
    ///
    /// * the image must fit the slot;
    /// * `min_from` must not be above the running version;
    /// * [`Origin::Auto`] only moves forward: the version must be greater than the running
    ///   one. [`Origin::Owner`] and [`Origin::Bot`] may install any version.
    pub fn check(&self, me: &Identity, slot_len: u32, origin: Origin) -> Result<(), Refusal> {
        if self.image_len > slot_len {
            return Err(Refusal::TooLarge(self.image_len, slot_len));
        }
        if self.min_from > me.running {
            return Err(Refusal::NeedsStep(self.min_from));
        }
        if origin == Origin::Auto && self.version <= me.running {
            return Err(Refusal::NotNewer(self.version));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    fn header() -> Header {
        Header {
            image: BoardId::new("core2-v13").unwrap(),
            version: Version::new(1, 4, 0),
            min_from: Version::new(1, 0, 0),
            image_len: 1000,
            sha256: [7; 32],
            build: Header::build_tag("1.4.0+gabc"),
            trailer_len: 0,
        }
    }

    #[test]
    fn round_trip_and_damage() {
        let h = header();
        let bytes = h.encode();
        assert_eq!(Header::parse(&bytes), Ok(h));
        assert_eq!(h.build_str(), "1.4.0+gabc");
        assert_eq!(h.package_len(), 1128);
        assert_eq!(Header::parse(&bytes[..127]), Err(HeaderError::Short));
        // every single-bit error is caught
        for bit in 0..HEADER_LEN * 8 {
            let mut bad = bytes;
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(Header::parse(&bad).is_err(), "bit {bit}");
        }
        let mut other = bytes;
        other[..4].copy_from_slice(b"\x7fELF");
        assert_eq!(Header::parse(&other), Err(HeaderError::BadMagic));
    }

    #[test]
    fn pre_releases_beside_the_numbers() {
        // a release leaves bytes 44..48 zero, as headers before pre-releases had them
        let bytes = header().encode();
        assert_eq!(bytes[44..48], [0; 4]);
        assert_eq!(bytes[32..36], 0x0104_0000u32.to_le_bytes());
        let h = Header {
            version: Version::rc(1, 5, 0, 3),
            min_from: Version::parse("1.4.0-rc.1").unwrap(),
            ..header()
        };
        let bytes = h.encode();
        assert_eq!(bytes[32..36], 0x0105_0000u32.to_le_bytes());
        assert_eq!(Header::parse(&bytes), Ok(h));
    }

    fn reseal(b: &mut [u8; HEADER_LEN]) {
        let crc = crc32(&b[..124]);
        b[124..].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn unknown_format_compression_and_bad_fields() {
        let mut b = header().encode();
        b[4] = 2;
        reseal(&mut b);
        assert_eq!(Header::parse(&b), Err(HeaderError::UnsupportedFormat(2)));
        let mut b = header().encode();
        b[8] = 1;
        reseal(&mut b);
        assert_eq!(
            Header::parse(&b),
            Err(HeaderError::UnsupportedCompression(1))
        );
        let mut b = header().encode();
        b[40..44].copy_from_slice(&0u32.to_le_bytes());
        reseal(&mut b);
        assert_eq!(Header::parse(&b), Err(HeaderError::Malformed));
        let mut b = header().encode();
        b[12..16].copy_from_slice(&(MAX_TRAILER + 1).to_le_bytes());
        reseal(&mut b);
        assert_eq!(Header::parse(&b), Err(HeaderError::Malformed));
        let mut b = header().encode();
        b[16] = b'M';
        reseal(&mut b);
        assert_eq!(Header::parse(&b), Err(HeaderError::Malformed));
        // reserved bytes and a trailer are tolerated: room for later extensions
        let mut b = header().encode();
        b[112] = 0x55;
        b[12..16].copy_from_slice(&64u32.to_le_bytes());
        reseal(&mut b);
        let h = Header::parse(&b).unwrap();
        assert_eq!(h.trailer_len, 64);
        assert_eq!(h.data_offset(), 192);
    }

    #[test]
    fn acceptance_rule() {
        let h = header();
        let me = |running| Identity {
            board: BoardId::new("core2-v13").unwrap(),
            chip_id: 0,
            running,
        };
        let v = Version::new;
        assert_eq!(h.check(&me(v(1, 3, 0)), 4096, Origin::Auto), Ok(()));
        assert_eq!(
            h.check(&me(v(1, 4, 0)), 4096, Origin::Auto),
            Err(Refusal::NotNewer(v(1, 4, 0)))
        );
        assert_eq!(
            h.check(&me(v(1, 5, 0)), 4096, Origin::Auto),
            Err(Refusal::NotNewer(v(1, 4, 0)))
        );
        // by hand: the same or an older version is fine
        assert_eq!(h.check(&me(v(1, 4, 0)), 4096, Origin::Owner), Ok(()));
        assert_eq!(h.check(&me(v(1, 5, 0)), 4096, Origin::Bot), Ok(()));
        // but never across the step or into a slot that is too small
        for origin in [Origin::Auto, Origin::Owner, Origin::Bot] {
            assert_eq!(
                h.check(&me(v(0, 9, 0)), 4096, origin),
                Err(Refusal::NeedsStep(v(1, 0, 0)))
            );
            assert_eq!(
                h.check(&me(v(1, 3, 0)), 999, origin),
                Err(Refusal::TooLarge(1000, 999))
            );
        }
        // a board: on the package's list, or named by the manifest, or the package's own
        let list = |text: &[u8]| {
            let mut t = std::vec![9, 0, 2, 0, 1, 2]; // (a record of the future)
            t.extend_from_slice(&RECORD_BOARDS.to_le_bytes());
            t.extend_from_slice(&(text.len() as u16).to_le_bytes());
            t.extend_from_slice(text);
            t
        };
        let mine = me(v(1, 0, 0)).board;
        assert_eq!(Holds::of(&list(b"core2-v10 core2-v13"), &mine), Holds::Yes);
        assert_eq!(Holds::of(&list(b"core2-v130 core2-v1"), &mine), Holds::No);
        assert_eq!(Holds::of(&list(b""), &mine), Holds::No);
        assert_eq!(Holds::of(&[], &mine), Holds::Unsaid);
        let cut = list(b"core2-v13");
        assert_eq!(Holds::of(&cut[..cut.len() - 1], &mine), Holds::Unsaid);
        let new = Header {
            image: BoardId::new("esp32-new").unwrap(),
            ..h
        };
        let refused = |h: &Header| Err(Refusal::WrongBoard(h.image));
        let id = me(v(1, 0, 0));
        for announced in [None, Some(&new.image)] {
            assert_eq!(new.check_board(Holds::Yes, announced, &id), Ok(()));
            assert_eq!(new.check_board(Holds::No, announced, &id), refused(&new));
        }
        let told = Some(&new.image);
        assert_eq!(new.check_board(Holds::Unsaid, told, &id), Ok(()));
        assert_eq!(new.check_board(Holds::Unsaid, None, &id), refused(&new));
        assert_eq!(h.check_board(Holds::Unsaid, None, &id), Ok(()));
        assert!(BoardId::new("").is_none());
        assert!(BoardId::new("seventeen-letters").is_none());
        assert!(BoardId::new("Has Space").is_none());
    }
}
