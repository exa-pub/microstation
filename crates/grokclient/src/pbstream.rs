//! A streaming protobuf reader: walks the fields of a message straight off a [`ByteStream`]
//! without ever holding the message in memory.
//!
//! The caller drives it: read a tag, then read, pipe or skip the value. Nested messages are
//! handled by remembering the absolute end position ([`PbReader::enter`]) and reading tags until
//! it is reached. This is what lets a 100 MiB `upload` frame pass through a few kilobytes of RAM.

use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, ProtocolError, Result};
use crate::stream::ByteStream;

/// Protobuf wire types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire {
    Varint,
    Fixed64,
    Len,
    Fixed32,
}

/// A field tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tag {
    pub field: u32,
    pub wire: Wire,
}

const BAD: Error = Error::Protocol(ProtocolError::BadProto);

/// The reader. `pos` counts every byte consumed, so message ends can be absolute positions.
pub struct PbReader<S: ByteStream> {
    src: S,
    pos: u64,
}

impl<S: ByteStream> PbReader<S> {
    pub fn new(src: S) -> Self {
        Self { src, pos: 0 }
    }

    /// Bytes consumed so far.
    pub fn pos(&self) -> u64 {
        self.pos
    }

    pub fn into_inner(self) -> S {
        self.src
    }

    async fn byte(&mut self) -> Result<Option<u8>> {
        let got = self.src.fill().await?;
        let Some(&b) = got.first() else {
            return Ok(None);
        };
        self.src.consume(1);
        self.pos += 1;
        Ok(Some(b))
    }

    async fn varint_or_eof(&mut self) -> Result<Option<u64>> {
        let mut value = 0u64;
        for i in 0..10u32 {
            let Some(b) = self.byte().await? else {
                return if i == 0 {
                    Ok(None)
                } else {
                    Err(ProtocolError::Truncated.into())
                };
            };
            if i == 9 && b > 1 {
                return Err(BAD);
            }
            value |= u64::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                return Ok(Some(value));
            }
        }
        Err(BAD)
    }

    /// Reads a varint value.
    pub async fn varint(&mut self) -> Result<u64> {
        self.varint_or_eof()
            .await?
            .ok_or(Error::Protocol(ProtocolError::Truncated))
    }

    /// Reads the next tag of the message that ends at `end` (`None`: the message is the whole
    /// stream). `Ok(None)` at the end of the message.
    pub async fn tag(&mut self, end: Option<u64>) -> Result<Option<Tag>> {
        match end {
            Some(end) if self.pos == end => return Ok(None),
            Some(end) if self.pos > end => return Err(BAD),
            _ => {}
        }
        let Some(raw) = self.varint_or_eof().await? else {
            return if end.is_none() {
                Ok(None)
            } else {
                Err(ProtocolError::Truncated.into())
            };
        };
        let field = raw >> 3;
        if field == 0 || field > u64::from(u32::MAX >> 3) {
            return Err(BAD);
        }
        let wire = match raw & 7 {
            0 => Wire::Varint,
            1 => Wire::Fixed64,
            2 => Wire::Len,
            5 => Wire::Fixed32,
            // Groups are long gone and never appear in this protocol.
            _ => return Err(BAD),
        };
        Ok(Some(Tag {
            field: field as u32,
            wire,
        }))
    }

    /// Reads the length prefix of a length-delimited field inside the message ending at `end`
    /// and returns the absolute end position of the field's payload.
    pub async fn enter(&mut self, end: Option<u64>) -> Result<u64> {
        let len = self.varint().await?;
        let field_end = self.pos.checked_add(len).ok_or(BAD)?;
        if end.is_some_and(|e| field_end > e) {
            return Err(BAD);
        }
        Ok(field_end)
    }

    /// The next piece of the payload that ends at `end`: a non-empty slice, or an empty one at
    /// the end. Call [`PbReader::advance`] with the number of bytes used.
    pub async fn chunk(&mut self, end: u64) -> Result<&[u8]> {
        if self.pos >= end {
            return Ok(&[]);
        }
        let want = end - self.pos;
        let got = self.src.fill().await?;
        if got.is_empty() {
            return Err(ProtocolError::Truncated.into());
        }
        let n = (got.len() as u64).min(want) as usize;
        Ok(&got[..n])
    }

    /// Consumes `n` bytes of the slice returned by the last [`PbReader::chunk`].
    pub fn advance(&mut self, n: usize) {
        self.src.consume(n);
        self.pos += n as u64;
    }

    /// Skips to the absolute position `end`.
    pub async fn skip_to(&mut self, end: u64) -> Result<()> {
        loop {
            let n = self.chunk(end).await?.len();
            if n == 0 {
                return Ok(());
            }
            self.advance(n);
        }
    }

    /// Skips the value of a field with the given wire type.
    pub async fn skip(&mut self, wire: Wire, end: Option<u64>) -> Result<()> {
        match wire {
            Wire::Varint => {
                self.varint().await?;
            }
            Wire::Fixed64 => self.skip_fixed(8, end).await?,
            Wire::Fixed32 => self.skip_fixed(4, end).await?,
            Wire::Len => {
                let field_end = self.enter(end).await?;
                self.skip_to(field_end).await?;
            }
        }
        Ok(())
    }

    async fn skip_fixed(&mut self, n: u64, end: Option<u64>) -> Result<()> {
        let field_end = self.pos + n;
        if end.is_some_and(|e| field_end > e) {
            return Err(BAD);
        }
        self.skip_to(field_end).await
    }

    /// Reads a length-delimited field into `out` (cleared first). If the field is longer than
    /// `max` bytes it is skipped instead and `false` is returned.
    pub async fn bytes(&mut self, end: Option<u64>, max: usize, out: &mut Vec<u8>) -> Result<bool> {
        out.clear();
        let field_end = self.enter(end).await?;
        let len = field_end - self.pos;
        if len > max as u64 {
            self.skip_to(field_end).await?;
            return Ok(false);
        }
        // Grow as the bytes actually arrive: the announced length is not trusted with memory.
        loop {
            let piece = self.chunk(field_end).await?;
            let n = piece.len();
            if n == 0 {
                return Ok(true);
            }
            out.extend_from_slice(piece);
            self.advance(n);
        }
    }

    /// Reads a string field of at most `max` bytes; invalid UTF-8 is replaced. `None` if the
    /// field was longer (and skipped).
    pub async fn string(&mut self, end: Option<u64>, max: usize) -> Result<Option<String>> {
        let mut raw = Vec::new();
        if !self.bytes(end, max, &mut raw).await? {
            return Ok(None);
        }
        Ok(Some(match String::from_utf8(raw) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        }))
    }

    /// Reads a string field, keeping at most the first `max` bytes of it (cut at a character
    /// boundary). Returns the text and whether it was cut.
    pub async fn string_prefix(&mut self, end: Option<u64>, max: usize) -> Result<(String, bool)> {
        let field_end = self.enter(end).await?;
        let mut raw: Vec<u8> = Vec::new();
        let mut cut = false;
        loop {
            let piece = self.chunk(field_end).await?;
            let n = piece.len();
            if n == 0 {
                break;
            }
            let room = max - raw.len().min(max);
            raw.extend_from_slice(&piece[..n.min(room)]);
            cut |= n > room;
            self.advance(n);
        }
        let mut text = String::from_utf8_lossy(&raw).into_owned();
        if cut {
            // A character split by the cut became U+FFFD; drop it.
            while text.ends_with('\u{FFFD}') {
                text.pop();
            }
        }
        Ok((text, cut))
    }

    /// Reads a varint field as bool.
    pub async fn boolean(&mut self) -> Result<bool> {
        Ok(self.varint().await? != 0)
    }
}

/// Number of bytes of `value` as a varint.
pub fn varint_len(value: u64) -> usize {
    (64 - (value | 1).leading_zeros()).div_ceil(7) as usize
}

/// Appends a varint.
pub fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Appends the tag of a field.
pub fn put_tag(out: &mut Vec<u8>, field: u32, wire: u8) {
    put_varint(out, (u64::from(field) << 3) | u64::from(wire));
}

/// Appends a length-delimited field.
pub fn put_bytes(out: &mut Vec<u8>, field: u32, data: &[u8]) {
    put_tag(out, field, 2);
    put_varint(out, data.len() as u64);
    out.extend_from_slice(data);
}

/// Appends a string field unless it is empty (proto3 default).
pub fn put_str(out: &mut Vec<u8>, field: u32, text: &str) {
    if !text.is_empty() {
        put_bytes(out, field, text.as_bytes());
    }
}

/// Appends a varint field unless it is zero (proto3 default).
pub fn put_uint(out: &mut Vec<u8>, field: u32, value: u64) {
    if value != 0 {
        put_tag(out, field, 0);
        put_varint(out, value);
    }
}

/// Encoded size of a length-delimited field with a payload of `len` bytes.
pub fn len_field_size(field: u32, len: usize) -> usize {
    varint_len(u64::from(field) << 3) + varint_len(len as u64) + len
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::SliceStream;
    use crate::testutil::block_on;
    use alloc::vec;

    fn sample() -> Vec<u8> {
        // { 1: "id", 2: { 1: "req", 3: { 1: "path", 3: <300 bytes>, 4: true } }, 3: 12345 }
        let mut upload = Vec::new();
        put_str(&mut upload, 1, "path");
        put_bytes(&mut upload, 3, &[7u8; 300]);
        put_uint(&mut upload, 4, 1);
        let mut frame = Vec::new();
        put_str(&mut frame, 1, "req");
        put_bytes(&mut frame, 3, &upload);
        let mut out = Vec::new();
        put_str(&mut out, 1, "id");
        put_bytes(&mut out, 2, &frame);
        put_uint(&mut out, 3, 12345);
        out
    }

    async fn walk(data: &[u8], piece: usize) -> Result<(String, String, String, usize, bool, u64)> {
        let mut r = PbReader::new(SliceStream::pieces(data, piece));
        let (mut id, mut req, mut path, mut data_len, mut flag, mut n) =
            (String::new(), String::new(), String::new(), 0, false, 0);
        while let Some(t) = r.tag(None).await? {
            match (t.field, t.wire) {
                (1, Wire::Len) => id = r.string(None, 64).await?.unwrap_or_default(),
                (2, Wire::Len) => {
                    let end = r.enter(None).await?;
                    while let Some(t) = r.tag(Some(end)).await? {
                        match (t.field, t.wire) {
                            (1, Wire::Len) => {
                                req = r.string(Some(end), 64).await?.unwrap_or_default()
                            }
                            (3, Wire::Len) => {
                                let uend = r.enter(Some(end)).await?;
                                while let Some(t) = r.tag(Some(uend)).await? {
                                    match (t.field, t.wire) {
                                        (1, Wire::Len) => {
                                            path =
                                                r.string(Some(uend), 64).await?.unwrap_or_default()
                                        }
                                        (3, Wire::Len) => {
                                            let dend = r.enter(Some(uend)).await?;
                                            loop {
                                                let c = r.chunk(dend).await?.len();
                                                if c == 0 {
                                                    break;
                                                }
                                                data_len += c;
                                                r.advance(c);
                                            }
                                        }
                                        (4, Wire::Varint) => flag = r.boolean().await?,
                                        (_, w) => r.skip(w, Some(uend)).await?,
                                    }
                                }
                            }
                            (_, w) => r.skip(w, Some(end)).await?,
                        }
                    }
                }
                (3, Wire::Varint) => n = r.varint().await?,
                (_, w) => r.skip(w, None).await?,
            }
        }
        Ok((id, req, path, data_len, flag, n))
    }

    #[test]
    fn walks_nested_messages_at_any_split() {
        let data = sample();
        for piece in [1, 2, 3, 7, 64, 4096] {
            let got = block_on(walk(&data, piece)).unwrap();
            assert_eq!(
                got,
                ("id".into(), "req".into(), "path".into(), 300, true, 12345),
                "piece {piece}"
            );
        }
    }

    #[test]
    fn truncation_and_garbage_are_errors_not_panics() {
        let data = sample();
        for cut in 0..data.len() {
            let r = block_on(walk(&data[..cut], 5));
            // A cut exactly between top-level fields is a valid shorter message.
            if let Ok((_, _, _, len, _, _)) = r {
                assert!(len == 0 || len == 300);
            }
        }
        // Length running past the parent.
        let mut bad = Vec::new();
        put_tag(&mut bad, 2, 2);
        put_varint(&mut bad, 3);
        bad.extend_from_slice(&[0x1a, 0x7f, 0x00]);
        assert!(block_on(walk(&bad, 1)).is_err());
        // Overlong varint, group wire type, field number zero.
        assert!(block_on(walk(&[0x80; 11], 3)).is_err());
        assert!(block_on(walk(&[0x0b], 1)).is_err());
        assert!(block_on(walk(&[0x00, 0x00], 1)).is_err());
    }

    #[test]
    fn oversized_fields_are_skipped_and_prefixes_cut() {
        let mut data = Vec::new();
        put_bytes(&mut data, 1, &[b'x'; 100]);
        put_str(&mut data, 2, "héllo wörld");
        block_on(async {
            let mut r = PbReader::new(SliceStream::pieces(&data, 9));
            assert_eq!(r.tag(None).await.unwrap().unwrap().field, 1);
            let mut out = vec![1, 2, 3];
            assert!(!r.bytes(None, 99, &mut out).await.unwrap());
            assert!(out.is_empty());
            assert_eq!(r.tag(None).await.unwrap().unwrap().field, 2);
            let (text, cut) = r.string_prefix(None, 2).await.unwrap();
            assert_eq!((text.as_str(), cut), ("h", true));
            assert_eq!(r.tag(None).await.unwrap(), None);
        });
    }

    #[test]
    fn varint_sizes() {
        for v in [
            0u64,
            1,
            127,
            128,
            16383,
            16384,
            u64::from(u32::MAX),
            u64::MAX,
        ] {
            let mut out = Vec::new();
            put_varint(&mut out, v);
            assert_eq!(out.len(), varint_len(v), "{v}");
        }
        assert_eq!(len_field_size(3, 300), 1 + 2 + 300);
    }
}
