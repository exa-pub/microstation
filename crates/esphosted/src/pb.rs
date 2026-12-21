//! The protobuf wire format, as much as the RPC messages use: varints (int32, uint32, bool,
//! enums), length-delimited bytes and nested messages.
use alloc::vec::Vec;

const VARINT: u32 = 0;
const FIXED64: u32 = 1;
const LEN: u32 = 2;
const FIXED32: u32 = 5;

/// Appends fields to a message.
pub struct Writer<'a>(pub &'a mut Vec<u8>);

impl Writer<'_> {
    fn varint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.0.push(v as u8 | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }

    fn key(&mut self, field: u32, wire: u32) {
        self.varint(u64::from(field << 3 | wire));
    }

    /// A uint32, uint64, bool or enum field; zero is left out (proto3).
    pub fn uint(&mut self, field: u32, v: u64) {
        if v != 0 {
            self.key(field, VARINT);
            self.varint(v);
        }
    }

    /// An int32 field (a negative one takes ten bytes, as protobuf sign-extends it).
    pub fn int(&mut self, field: u32, v: i32) {
        self.uint(field, i64::from(v) as u64);
    }

    pub fn bytes(&mut self, field: u32, b: &[u8]) {
        self.key(field, LEN);
        self.varint(b.len() as u64);
        self.0.extend_from_slice(b);
    }

    /// A nested message, written by `f` (present even when empty).
    pub fn msg(&mut self, field: u32, f: impl FnOnce(&mut Writer<'_>)) {
        self.key(field, LEN);
        let at = self.0.len();
        f(&mut Writer(self.0));
        let n = self.0.len() - at;
        let mut len = [0u8; 5];
        let mut k = 0;
        let mut v = n;
        loop {
            len[k] = v as u8 & 0x7f;
            v >>= 7;
            if v == 0 {
                break;
            }
            len[k] |= 0x80;
            k += 1;
        }
        self.0.splice(at..at, len[..=k].iter().copied());
    }
}

/// A field's value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed(u64),
}

impl<'a> Value<'a> {
    pub fn uint(self) -> u64 {
        match self {
            Value::Varint(v) | Value::Fixed(v) => v,
            Value::Bytes(_) => 0,
        }
    }

    pub fn int(self) -> i32 {
        self.uint() as i32
    }

    pub fn bytes(self) -> &'a [u8] {
        match self {
            Value::Bytes(b) => b,
            _ => &[],
        }
    }
}

/// The message is cut short or uses a wire type the RPC does not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Malformed;

/// The fields of a message, in order.
pub struct Reader<'a>(pub &'a [u8]);

impl<'a> Reader<'a> {
    fn varint(&mut self) -> Result<u64, Malformed> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let (&b, rest) = self.0.split_first().ok_or(Malformed)?;
            self.0 = rest;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(Malformed)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Malformed> {
        if self.0.len() < n {
            return Err(Malformed);
        }
        let all: &'a [u8] = self.0;
        let (a, b) = all.split_at(n);
        self.0 = b;
        Ok(a)
    }
}

impl<'a> Iterator for Reader<'a> {
    type Item = Result<(u32, Value<'a>), Malformed>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        let r = (|| {
            let key = self.varint()?;
            let field = (key >> 3) as u32;
            let v = match (key & 7) as u32 {
                VARINT => Value::Varint(self.varint()?),
                LEN => {
                    let n = self.varint()? as usize;
                    Value::Bytes(self.take(n)?)
                }
                FIXED32 => {
                    let b = self.take(4)?;
                    Value::Fixed(u64::from(u32::from_le_bytes(b.try_into().unwrap())))
                }
                FIXED64 => {
                    let b = self.take(8)?;
                    Value::Fixed(u64::from_le_bytes(b.try_into().unwrap()))
                }
                _ => return Err(Malformed),
            };
            Ok((field, v))
        })();
        if r.is_err() {
            self.0 = &[];
        }
        Some(r)
    }
}
