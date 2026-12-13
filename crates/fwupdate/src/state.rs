//! The updater's record between boots: which package is being downloaded and how far, what is
//! staged in the other slot, which update failed. 96 bytes, kept by the station's key-value
//! store behind [`StateStore`]. Boot selection is *not* here (that is otadata, read by the
//! bootloader); losing this record only costs a download.

use crate::Version;
use crate::crc::crc32;
use crate::otadata::RejectReason;
use crate::package::Origin;

pub const STATE_LEN: usize = 96;
const STATE_MAGIC: u16 = 0x5546; // "FU"
const STATE_VERSION: u8 = 1;

/// Where the station keeps the record. The store must be atomic (a `store` interrupted by a
/// power cut leaves the old record or the new one) — the firmware's `kv` partition
/// (sequential-storage) is.
pub trait StateStore {
    type Error: core::fmt::Debug;

    /// Read the record into `buf`; `Ok(false)` if there is none.
    async fn load(&mut self, buf: &mut [u8; STATE_LEN]) -> Result<bool, Self::Error>;

    async fn store(&mut self, record: &[u8; STATE_LEN]) -> Result<(), Self::Error>;
}

/// What the updater is in the middle of.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Phase {
    /// Nothing.
    #[default]
    Idle,
    /// The target image is being written to the other slot; `written` bytes are there.
    Downloading,
    /// The other slot holds the complete, verified target image; not selected yet.
    Staged,
    /// The other slot has been selected for the next boot (or is on trial right now).
    Activated,
}

/// The package the updater is working on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Target {
    pub version: Version,
    pub image_len: u32,
    pub sha256: [u8; 32],
    /// Offset of the image in the package file (for resuming a download).
    pub data_offset: u32,
    pub origin: Origin,
}

/// An update that was undone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Failed {
    pub version: Version,
    /// First 8 bytes of the image's SHA-256 ([0; 8] if unknown).
    pub sha8: [u8; 8],
    pub reason: RejectReason,
    /// How often this image was tried and undone.
    pub count: u8,
}

/// The whole record.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct State {
    pub phase: Phase,
    pub target: Option<Target>,
    /// Image bytes safely in the slot (a multiple of 4096 unless complete).
    pub written: u32,
    pub failed: Option<Failed>,
}

impl State {
    pub fn encode(&self) -> [u8; STATE_LEN] {
        let mut b = [0u8; STATE_LEN];
        b[0..2].copy_from_slice(&STATE_MAGIC.to_le_bytes());
        b[2] = STATE_VERSION;
        b[3] = match self.phase {
            Phase::Idle => 0,
            Phase::Downloading => 1,
            Phase::Staged => 2,
            Phase::Activated => 3,
        };
        if let Some(t) = &self.target {
            b[4] = 1;
            b[5] = match t.origin {
                Origin::Auto => 0,
                Origin::Owner => 1,
                Origin::Bot => 2,
            };
            b[8..12].copy_from_slice(&t.version.numbers().to_le_bytes());
            // (pre-release ranks inverted: a release keeps the zero of older records)
            b[69] = !t.version.rank();
            b[12..16].copy_from_slice(&t.image_len.to_le_bytes());
            b[16..20].copy_from_slice(&t.data_offset.to_le_bytes());
            b[24..56].copy_from_slice(&t.sha256);
        }
        b[20..24].copy_from_slice(&self.written.to_le_bytes());
        if let Some(f) = &self.failed {
            b[6] = 1;
            b[7] = f.reason.to_u8();
            b[56..60].copy_from_slice(&f.version.numbers().to_le_bytes());
            b[70] = !f.version.rank();
            b[60..68].copy_from_slice(&f.sha8);
            b[68] = f.count;
        }
        let crc = crc32(&b[..STATE_LEN - 4]);
        b[STATE_LEN - 4..].copy_from_slice(&crc.to_le_bytes());
        b
    }

    /// `None` for anything that is not a record of this version (treated as "no record").
    pub fn decode(b: &[u8; STATE_LEN]) -> Option<State> {
        let le = |at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        if u16::from_le_bytes([b[0], b[1]]) != STATE_MAGIC
            || b[2] != STATE_VERSION
            || crc32(&b[..STATE_LEN - 4]) != le(STATE_LEN - 4)
        {
            return None;
        }
        let phase = match b[3] {
            0 => Phase::Idle,
            1 => Phase::Downloading,
            2 => Phase::Staged,
            3 => Phase::Activated,
            _ => return None,
        };
        let target = (b[4] == 1).then(|| {
            let mut sha256 = [0u8; 32];
            sha256.copy_from_slice(&b[24..56]);
            Target {
                version: Version::from_parts(le(8), !b[69]),
                image_len: le(12),
                data_offset: le(16),
                sha256,
                origin: match b[5] {
                    1 => Origin::Owner,
                    2 => Origin::Bot,
                    _ => Origin::Auto,
                },
            }
        });
        let failed = (b[6] == 1).then(|| {
            let mut sha8 = [0u8; 8];
            sha8.copy_from_slice(&b[60..68]);
            Failed {
                version: Version::from_parts(le(56), !b[70]),
                sha8,
                reason: RejectReason::from_u8(b[7]),
                count: b[68],
            }
        });
        if phase != Phase::Idle && target.is_none() {
            return None;
        }
        Some(State {
            phase,
            target,
            written: le(20),
            failed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let s = State {
            phase: Phase::Downloading,
            target: Some(Target {
                version: Version::new(1, 2, 3),
                image_len: 3_000_000,
                sha256: [9; 32],
                data_offset: 128,
                origin: Origin::Bot,
            }),
            written: 65536,
            failed: Some(Failed {
                version: Version::new(1, 2, 2),
                sha8: [1, 2, 3, 4, 5, 6, 7, 8],
                reason: RejectReason::TriesExhausted,
                count: 2,
            }),
        };
        let bytes = s.encode();
        assert_eq!(State::decode(&bytes), Some(s));
        assert_eq!(
            State::decode(&State::default().encode()),
            Some(State::default())
        );
        // damage, blank storage and garbage are "no record"
        for bit in 0..STATE_LEN * 8 {
            let mut bad = bytes;
            bad[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(State::decode(&bad), None);
        }
        assert_eq!(State::decode(&[0xFF; STATE_LEN]), None);
        assert_eq!(State::decode(&[0; STATE_LEN]), None);
        // releases leave the bytes of the pre-release ranks zero, as older records have them
        assert_eq!(bytes[69..71], [0, 0]);
        let mut rc = s;
        rc.target.as_mut().unwrap().version = Version::rc(1, 3, 0, 2);
        rc.failed.as_mut().unwrap().version = Version::rc(1, 3, 0, 1);
        assert_eq!(State::decode(&rc.encode()), Some(rc));
    }
}
