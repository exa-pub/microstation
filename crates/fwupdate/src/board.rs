//! Which board this is, written on the flash by the installer: a shared image (one for all boards
//! of a chip and a UI) finds its board's description by it (docs/decisions/shared-images.md).
//!
//! The record is at [`BOARD_AT`] on every chip and flash size: in the gap no partition table of
//! ours uses, between `phy_init` and the first application slot. Updates write slots, the
//! station's reset erases `kv`; only the installer writes here.
use crate::crc::crc32;
use crate::package::BoardId;

/// The flash address of the record; it has the sector to itself.
pub const BOARD_AT: u32 = 0x1_2000;
/// Its length: the mark, the id (NUL padded), the CRC-32 of both, little-endian.
pub const BOARD_LEN: usize = 28;
const MARK: [u8; 8] = *b"MSBOARD1";

/// The record for `id`.
pub fn board_record(id: &BoardId) -> [u8; BOARD_LEN] {
    let mut out = [0; BOARD_LEN];
    out[..8].copy_from_slice(&MARK);
    out[8..24].copy_from_slice(&id.0);
    let crc = crc32(&out[..24]);
    out[24..].copy_from_slice(&crc.to_le_bytes());
    out
}

/// The id a record holds; `None`: nothing written, or not whole.
pub fn read_board(record: &[u8; BOARD_LEN]) -> Option<BoardId> {
    let id: [u8; 16] = record[8..24].try_into().ok()?;
    let id = BoardId::new(BoardId(id).as_str())?;
    (board_record(&id) == *record).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_reads_back_and_nothing_else_does() {
        let id = BoardId::new("epaper-1in54-v2").unwrap();
        let r = board_record(&id);
        assert_eq!(read_board(&r), Some(id));
        assert_eq!(read_board(&[0xff; BOARD_LEN]), None);
        assert_eq!(read_board(&[0; BOARD_LEN]), None);
        for i in 0..BOARD_LEN {
            let mut bad = r;
            bad[i] ^= 1;
            assert_eq!(read_board(&bad), None, "byte {i}");
        }
        // (what tools/boarddesc/board_id.py writes)
        let known = b"MSBOARD1sticks3\0\0\0\0\0\0\0\0\0";
        assert_eq!(
            board_record(&BoardId::new("sticks3").unwrap())[..24],
            known[..]
        );
    }
}
