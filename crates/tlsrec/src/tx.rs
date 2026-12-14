//! The sending side: records sealed whole, with their tag (RFC 8446 §5.2, RFC 8439 §2.8).
use chachapoly::{block, poly_blocks, poly_key, poly_tag, whole_blocks};

use crate::keys::{Direction, Secret};
use crate::rx::{CT_ALERT, CT_HANDSHAKE};

/// Most content bytes of one record.
pub const MAX_CONTENT: usize = 16384;
/// What a record adds to its content: header, content type, tag.
pub const OVERHEAD: usize = 5 + 1 + 16;

/// ChaCha20-Poly1305 (RFC 8439 §2.8) in place: encrypts `data` and returns the tag over `aad`
/// and the ciphertext. The whole 64-byte blocks go through chachapoly's one pass (each block
/// loaded once: encrypted, and absorbed into the tag while it is in registers); only the
/// record's tail is done block by block.
pub fn seal_in_place(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], data: &mut [u8]) -> [u8; 16] {
    let mut w = [0u32; 16];
    block(&chachapoly::state(key, 0, nonce), &mut w);
    let mut otk = [0u8; 32];
    for (i, x) in w.iter().take(8).enumerate() {
        otk[4 * i..4 * i + 4].copy_from_slice(&x.to_le_bytes());
    }
    let (r, s) = poly_key(&otk);
    let mut acc = [0u32; 5];
    padded(&r, &mut acc, aad);
    let mut st = chachapoly::state(key, 1, nonce);
    let n = whole_blocks(data.as_ptr() as usize, data.len());
    if n > 0 {
        // SAFETY: `n` whole blocks as `whole_blocks` allows for this slice
        unsafe { chachapoly::seal_in_place(&mut st, &r, &mut acc, data.as_mut_ptr(), n) };
    }
    // (64 n is a multiple of Poly1305's 16-byte block: the tail goes on where it stopped)
    let tail = &mut data[64 * n..];
    for chunk in tail.chunks_mut(64) {
        block(&st, &mut w);
        st[12] = st[12].wrapping_add(1);
        for (j, b) in chunk.iter_mut().enumerate() {
            *b ^= (w[j / 4] >> (8 * (j % 4))) as u8;
        }
    }
    padded(&r, &mut acc, tail);
    let mut lens = [0u8; 16];
    lens[..8].copy_from_slice(&(aad.len() as u64).to_le_bytes());
    lens[8..].copy_from_slice(&(data.len() as u64).to_le_bytes());
    poly_blocks(&r, &mut acc, &lens);
    poly_tag(&acc, &s)
}

/// Poly1305 over `data` padded with zeros to a whole number of 16-byte blocks.
fn padded(r: &[u32; 4], acc: &mut [u32; 5], data: &[u8]) {
    let whole = data.len() & !15;
    poly_blocks(r, acc, &data[..whole]);
    if whole < data.len() {
        let mut last = [0u8; 16];
        last[..data.len() - whole].copy_from_slice(&data[whole..]);
        poly_blocks(r, acc, &last);
    }
}

/// The send side of a connection.
pub struct Writer {
    dir: Direction,
}

impl Writer {
    /// From our `*_application_traffic_secret_0`.
    pub fn new(secret: &Secret) -> Self {
        Self {
            dir: Direction::new(secret),
        }
    }

    pub fn direction(&self) -> &Direction {
        &self.dir
    }

    /// Seals `content` (at most [`MAX_CONTENT`] bytes) as one record of inner type `ty` into
    /// `out` (at least `content.len() + OVERHEAD` bytes); returns the record's length.
    pub fn seal(&mut self, ty: u8, content: &[u8], out: &mut [u8]) -> usize {
        assert!(content.len() <= MAX_CONTENT);
        out[5..5 + content.len()].copy_from_slice(content);
        out[5 + content.len()] = ty;
        self.seal_inner(content.len() + 1, out)
    }

    /// Seals the inner plaintext (content, type, padding) already at `out[5..5 + n]`.
    pub(crate) fn seal_inner(&mut self, n: usize, out: &mut [u8]) -> usize {
        let len = n + 16;
        out[0] = 23;
        out[1] = 3;
        out[2] = 3;
        out[3..5].copy_from_slice(&(len as u16).to_be_bytes());
        let (head, rest) = out.split_at_mut(5);
        let tag = seal_in_place(self.dir.key(), &self.dir.nonce(), head, &mut rest[..n]);
        rest[n..n + 16].copy_from_slice(&tag);
        self.dir.seq += 1;
        5 + len
    }

    /// Our KeyUpdate (`requested`: ask the peer to update too): the record to send, sealed with
    /// the current key; the key changes after it.
    pub fn key_update(&mut self, requested: bool, out: &mut [u8]) -> usize {
        let n = self.seal(CT_HANDSHAKE, &[24, 0, 0, 1, u8::from(requested)], out);
        self.dir.update();
        n
    }

    /// A close_notify alert.
    pub fn close_notify(&mut self, out: &mut [u8]) -> usize {
        self.seal(CT_ALERT, &[1, 0], out)
    }

    /// A fatal alert (`description`, e.g. [`crate::ALERT_BAD_RECORD_MAC`]).
    pub fn fatal_alert(&mut self, description: u8, out: &mut [u8]) -> usize {
        self.seal(CT_ALERT, &[2, description], out)
    }
}
