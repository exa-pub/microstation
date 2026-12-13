//! A small incremental (push) JSON tokenizer and a few writing helpers.
//!
//! The parser never holds a document in memory: input arrives in arbitrary pieces (straight off
//! the socket) and events go to a [`JsonHandler`]. String values are delivered in chunks, so a
//! consumer can keep the first N bytes of a huge string and drop the rest. Keys are delivered
//! whole but cut to [`KEY_MAX`] bytes. Malformed input yields an error, never a panic.

use alloc::string::String;
use alloc::vec::Vec;

/// Longest key delivered to the handler; longer keys are cut (at a character boundary).
pub const KEY_MAX: usize = 48;
/// Longest number text delivered to the handler.
pub const NUM_MAX: usize = 40;
/// Deepest nesting accepted.
pub const MAX_DEPTH: u8 = 64;

/// Receives the events of a JSON document. All methods default to "ignore".
pub trait JsonHandler {
    fn begin_object(&mut self) {}
    fn end_object(&mut self) {}
    fn begin_array(&mut self) {}
    fn end_array(&mut self) {}
    /// A complete object key.
    fn key(&mut self, _key: &str) {}
    /// A string value starts.
    fn string_begin(&mut self) {}
    /// The next piece of the current string value, unescaped. Never empty.
    fn string_chunk(&mut self, _chunk: &str) {}
    fn string_end(&mut self) {}
    /// A number, as written.
    fn number(&mut self, _text: &str) {}
    fn boolean(&mut self, _value: bool) {}
    fn null(&mut self) {}
}

/// Why a document was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonError {
    /// Not JSON.
    Syntax,
    /// Nested deeper than [`MAX_DEPTH`].
    TooDeep,
    /// The input ended inside a value.
    Truncated,
}

impl core::fmt::Display for JsonError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            JsonError::Syntax => "invalid JSON",
            JsonError::TooDeep => "JSON nested too deeply",
            JsonError::Truncated => "JSON ended early",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// A value must follow.
    Value,
    /// A value or `]` (just after `[`).
    ValueOrEnd,
    /// A key or `}` (just after `{`).
    KeyOrEnd,
    /// A key (after a comma inside an object).
    Key,
    Colon,
    /// `,` or the closing bracket of the current container.
    AfterValue,
    InString,
    Escape,
    Unicode {
        digits: u8,
        acc: u16,
    },
    Number,
    Literal {
        which: u8,
        pos: u8,
    },
    /// The top-level value is complete; only white space may follow.
    Done,
}

const LITERALS: [&[u8]; 3] = [b"true", b"false", b"null"];

/// The incremental parser. Feed it the document in any number of pieces.
#[derive(Debug, Clone)]
pub struct JsonParser {
    state: State,
    /// One bit per open container, bit 0 = innermost; 1 = object.
    stack: u64,
    depth: u8,
    in_key: bool,
    key_cut: bool,
    key: [u8; KEY_MAX],
    key_len: u8,
    num: [u8; NUM_MAX],
    num_len: u8,
    /// Bytes of a UTF-8 sequence split across input pieces.
    carry: [u8; 4],
    carry_len: u8,
    /// A `\uD8xx` escape waiting for its low half.
    high: u16,
}

impl Default for JsonParser {
    fn default() -> Self {
        Self::new()
    }
}

impl JsonParser {
    pub const fn new() -> Self {
        Self {
            state: State::Value,
            stack: 0,
            depth: 0,
            in_key: false,
            key_cut: false,
            key: [0; KEY_MAX],
            key_len: 0,
            num: [0; NUM_MAX],
            num_len: 0,
            carry: [0; 4],
            carry_len: 0,
            high: 0,
        }
    }

    /// Current nesting depth (number of open containers).
    pub fn depth(&self) -> u8 {
        self.depth
    }

    /// True once the top-level value is complete.
    pub fn is_done(&self) -> bool {
        self.state == State::Done
    }

    fn out<H: JsonHandler>(&mut self, s: &str, h: &mut H) {
        if s.is_empty() {
            return;
        }
        if self.in_key {
            if self.key_cut {
                return;
            }
            let room = KEY_MAX - self.key_len as usize;
            let mut take = s.len().min(room);
            while take > 0 && !s.is_char_boundary(take) {
                take -= 1;
            }
            let at = self.key_len as usize;
            self.key[at..at + take].copy_from_slice(&s.as_bytes()[..take]);
            self.key_len += take as u8;
            self.key_cut = take < s.len();
        } else {
            h.string_chunk(s);
        }
    }

    fn flush_carry<H: JsonHandler>(&mut self, h: &mut H) {
        if self.carry_len > 0 {
            self.carry_len = 0;
            self.out("\u{FFFD}", h);
        }
    }

    /// Delivers raw string bytes, repairing invalid UTF-8 and joining sequences that were split
    /// across input pieces.
    fn emit<H: JsonHandler>(&mut self, mut data: &[u8], h: &mut H) {
        while self.carry_len > 0 && !data.is_empty() {
            let at = self.carry_len as usize;
            self.carry[at] = data[0];
            self.carry_len += 1;
            let buf = self.carry;
            match core::str::from_utf8(&buf[..self.carry_len as usize]) {
                Ok(s) => {
                    data = &data[1..];
                    self.carry_len = 0;
                    self.out(s, h);
                }
                Err(e) if e.error_len().is_none() && self.carry_len < 4 => data = &data[1..],
                Err(_) => {
                    // The sequence is broken; the byte just added may start a new one.
                    self.carry_len = 0;
                    self.out("\u{FFFD}", h);
                }
            }
        }
        while !data.is_empty() {
            match core::str::from_utf8(data) {
                Ok(s) => {
                    self.out(s, h);
                    return;
                }
                Err(e) => {
                    let (good, rest) = data.split_at(e.valid_up_to());
                    // Valid by construction; fall back to nothing rather than panic.
                    self.out(core::str::from_utf8(good).unwrap_or(""), h);
                    match e.error_len() {
                        Some(n) => {
                            self.out("\u{FFFD}", h);
                            data = &rest[n..];
                        }
                        None => {
                            let n = rest.len().min(3);
                            self.carry[..n].copy_from_slice(&rest[..n]);
                            self.carry_len = n as u8;
                            return;
                        }
                    }
                }
            }
        }
    }

    fn emit_char<H: JsonHandler>(&mut self, c: char, h: &mut H) {
        let mut buf = [0u8; 4];
        let s: &str = c.encode_utf8(&mut buf);
        self.out(s, h);
    }

    fn push(&mut self, object: bool) -> Result<(), JsonError> {
        if self.depth >= MAX_DEPTH {
            return Err(JsonError::TooDeep);
        }
        self.stack = (self.stack << 1) | u64::from(object);
        self.depth += 1;
        Ok(())
    }

    fn in_object(&self) -> bool {
        self.depth > 0 && self.stack & 1 == 1
    }

    fn value_done(&mut self) {
        self.state = if self.depth == 0 {
            State::Done
        } else {
            State::AfterValue
        };
    }

    fn close<H: JsonHandler>(&mut self, object: bool, h: &mut H) -> Result<(), JsonError> {
        if self.depth == 0 || self.in_object() != object {
            return Err(JsonError::Syntax);
        }
        self.stack >>= 1;
        self.depth -= 1;
        if object {
            h.end_object();
        } else {
            h.end_array();
        }
        self.value_done();
        Ok(())
    }

    fn start_value<H: JsonHandler>(&mut self, c: u8, h: &mut H) -> Result<(), JsonError> {
        match c {
            b'{' => {
                self.push(true)?;
                h.begin_object();
                self.state = State::KeyOrEnd;
            }
            b'[' => {
                self.push(false)?;
                h.begin_array();
                self.state = State::ValueOrEnd;
            }
            b'"' => {
                self.in_key = false;
                h.string_begin();
                self.state = State::InString;
            }
            b'-' | b'0'..=b'9' => {
                self.num[0] = c;
                self.num_len = 1;
                self.state = State::Number;
            }
            b't' => self.state = State::Literal { which: 0, pos: 1 },
            b'f' => self.state = State::Literal { which: 1, pos: 1 },
            b'n' => self.state = State::Literal { which: 2, pos: 1 },
            _ => return Err(JsonError::Syntax),
        }
        Ok(())
    }

    fn end_number<H: JsonHandler>(&mut self, h: &mut H) {
        let buf = self.num;
        let text = core::str::from_utf8(&buf[..self.num_len as usize]).unwrap_or("0");
        h.number(text);
        self.num_len = 0;
        self.value_done();
    }

    fn end_string<H: JsonHandler>(&mut self, h: &mut H) {
        self.flush_carry(h);
        if self.high != 0 {
            self.high = 0;
            self.out("\u{FFFD}", h);
        }
        if self.in_key {
            let buf = self.key;
            let len = self.key_len as usize;
            let key = match core::str::from_utf8(&buf[..len]) {
                Ok(k) => k,
                Err(e) => core::str::from_utf8(&buf[..e.valid_up_to()]).unwrap_or(""),
            };
            h.key(key);
            self.key_len = 0;
            self.in_key = false;
            self.state = State::Colon;
        } else {
            h.string_end();
            self.value_done();
        }
    }

    fn unicode<H: JsonHandler>(&mut self, unit: u16, h: &mut H) {
        if self.high != 0 {
            let high = self.high;
            self.high = 0;
            if (0xDC00..=0xDFFF).contains(&unit) {
                let c = 0x10000 + ((u32::from(high) - 0xD800) << 10) + (u32::from(unit) - 0xDC00);
                self.emit_char(char::from_u32(c).unwrap_or('\u{FFFD}'), h);
                return;
            }
            self.out("\u{FFFD}", h);
        }
        match unit {
            0xD800..=0xDBFF => self.high = unit,
            0xDC00..=0xDFFF => self.out("\u{FFFD}", h),
            _ => self.emit_char(char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}'), h),
        }
    }

    /// Consumes the next piece of the document.
    pub fn feed<H: JsonHandler>(&mut self, data: &[u8], h: &mut H) -> Result<(), JsonError> {
        let mut i = 0;
        while i < data.len() {
            let c = data[i];
            match self.state {
                State::InString => {
                    let run = data[i..]
                        .iter()
                        .position(|&b| b == b'"' || b == b'\\')
                        .unwrap_or(data.len() - i);
                    if run > 0 {
                        if self.high != 0 {
                            self.high = 0;
                            self.out("\u{FFFD}", h);
                        }
                        self.emit(&data[i..i + run], h);
                        i += run;
                        continue;
                    }
                    self.flush_carry(h);
                    if c == b'"' {
                        self.end_string(h);
                    } else {
                        self.state = State::Escape;
                    }
                    i += 1;
                }
                State::Escape => {
                    i += 1;
                    if c == b'u' {
                        self.state = State::Unicode { digits: 0, acc: 0 };
                        continue;
                    }
                    let ch = match c {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        _ => return Err(JsonError::Syntax),
                    };
                    if self.high != 0 {
                        self.high = 0;
                        self.out("\u{FFFD}", h);
                    }
                    self.emit_char(ch, h);
                    self.state = State::InString;
                }
                State::Unicode { digits, acc } => {
                    let v = match c {
                        b'0'..=b'9' => c - b'0',
                        b'a'..=b'f' => c - b'a' + 10,
                        b'A'..=b'F' => c - b'A' + 10,
                        _ => return Err(JsonError::Syntax),
                    };
                    i += 1;
                    let acc = (acc << 4) | u16::from(v);
                    if digits == 3 {
                        self.unicode(acc, h);
                        self.state = State::InString;
                    } else {
                        self.state = State::Unicode {
                            digits: digits + 1,
                            acc,
                        };
                    }
                }
                State::Number => {
                    if matches!(c, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') {
                        if (self.num_len as usize) < NUM_MAX {
                            self.num[self.num_len as usize] = c;
                            self.num_len += 1;
                        }
                        i += 1;
                    } else {
                        // The delimiter is handled by the next state.
                        self.end_number(h);
                    }
                }
                State::Literal { which, pos } => {
                    let word = LITERALS[which as usize];
                    if word.get(pos as usize) != Some(&c) {
                        return Err(JsonError::Syntax);
                    }
                    i += 1;
                    if pos as usize + 1 == word.len() {
                        match which {
                            0 => h.boolean(true),
                            1 => h.boolean(false),
                            _ => h.null(),
                        }
                        self.value_done();
                    } else {
                        self.state = State::Literal {
                            which,
                            pos: pos + 1,
                        };
                    }
                }
                _ if matches!(c, b' ' | b'\t' | b'\n' | b'\r') => i += 1,
                State::Value => {
                    self.start_value(c, h)?;
                    i += 1;
                }
                State::ValueOrEnd => {
                    if c == b']' {
                        self.close(false, h)?;
                    } else {
                        self.start_value(c, h)?;
                    }
                    i += 1;
                }
                State::KeyOrEnd | State::Key => {
                    if c == b'"' {
                        self.in_key = true;
                        self.key_cut = false;
                        self.key_len = 0;
                        self.state = State::InString;
                    } else if c == b'}' && self.state == State::KeyOrEnd {
                        self.close(true, h)?;
                    } else {
                        return Err(JsonError::Syntax);
                    }
                    i += 1;
                }
                State::Colon => {
                    if c != b':' {
                        return Err(JsonError::Syntax);
                    }
                    self.state = State::Value;
                    i += 1;
                }
                State::AfterValue => {
                    match c {
                        b',' => {
                            self.state = if self.in_object() {
                                State::Key
                            } else {
                                State::Value
                            }
                        }
                        b'}' => self.close(true, h)?,
                        b']' => self.close(false, h)?,
                        _ => return Err(JsonError::Syntax),
                    }
                    i += 1;
                }
                State::Done => return Err(JsonError::Syntax),
            }
        }
        Ok(())
    }

    /// Call at the end of the input: an error unless exactly one complete value was seen.
    pub fn finish<H: JsonHandler>(&mut self, h: &mut H) -> Result<(), JsonError> {
        if self.state == State::Number && self.depth == 0 {
            self.end_number(h);
        }
        if self.state == State::Done {
            Ok(())
        } else {
            Err(JsonError::Truncated)
        }
    }
}

/// Parses a complete document held in memory.
pub fn parse<H: JsonHandler>(doc: &[u8], h: &mut H) -> Result<(), JsonError> {
    let mut p = JsonParser::new();
    p.feed(doc, h)?;
    p.finish(h)
}

// ---------------------------------------------------------------------------------------------
// Flat extraction (small documents such as the auth answers)
// ---------------------------------------------------------------------------------------------

/// A scalar member of a JSON object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scalar {
    Str(String),
    /// The number as written.
    Num(String),
    Bool(bool),
    Null,
}

impl Scalar {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Scalar::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Scalar::Num(n) => n.parse().ok(),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Scalar::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

struct Flat<'k> {
    keys: &'k [&'k str],
    out: Vec<Option<Scalar>>,
    depth: u8,
    current: Option<usize>,
    text: String,
    max_len: usize,
}

impl Flat<'_> {
    fn set(&mut self, v: Scalar) {
        if self.depth == 1 {
            if let Some(i) = self.current.take() {
                self.out[i] = Some(v);
            }
        }
    }
}

impl JsonHandler for Flat<'_> {
    fn begin_object(&mut self) {
        self.depth = self.depth.saturating_add(1);
        if self.depth > 1 {
            self.current = None;
        }
    }
    fn end_object(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }
    fn begin_array(&mut self) {
        self.begin_object();
    }
    fn end_array(&mut self) {
        self.end_object();
    }
    fn key(&mut self, key: &str) {
        if self.depth == 1 {
            self.current = self.keys.iter().position(|k| *k == key);
        }
    }
    fn string_begin(&mut self) {
        self.text.clear();
    }
    fn string_chunk(&mut self, chunk: &str) {
        if self.depth == 1 && self.current.is_some() {
            push_capped(&mut self.text, chunk, self.max_len);
        }
    }
    fn string_end(&mut self) {
        let text = core::mem::take(&mut self.text);
        self.set(Scalar::Str(text));
    }
    fn number(&mut self, text: &str) {
        self.set(Scalar::Num(String::from(text)));
    }
    fn boolean(&mut self, value: bool) {
        self.set(Scalar::Bool(value));
    }
    fn null(&mut self) {
        self.set(Scalar::Null);
    }
}

/// Appends as much of `chunk` as fits into `max` bytes (cut at a character boundary). Returns
/// whether everything fitted.
pub fn push_capped(out: &mut String, chunk: &str, max: usize) -> bool {
    let room = max.saturating_sub(out.len());
    if chunk.len() <= room {
        out.push_str(chunk);
        return true;
    }
    let mut take = room;
    while take > 0 && !chunk.is_char_boundary(take) {
        take -= 1;
    }
    out.push_str(&chunk[..take]);
    false
}

/// Extracts scalar members of the top-level object by name. Strings are cut to `max_len` bytes.
/// The result has one entry per key, `None` where the member is absent or not a scalar.
pub fn extract(
    doc: &[u8],
    keys: &[&str],
    max_len: usize,
) -> Result<Vec<Option<Scalar>>, JsonError> {
    let mut flat = Flat {
        keys,
        out: alloc::vec![None; keys.len()],
        depth: 0,
        current: None,
        text: String::new(),
        max_len,
    };
    parse(doc, &mut flat)?;
    Ok(flat.out)
}

// ---------------------------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------------------------

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Appends `s` escaped for use inside a JSON string (without the quotes).
pub fn escape_into(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: &[u8] = match b {
            b'"' => b"\\\"",
            b'\\' => b"\\\\",
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            b'\t' => b"\\t",
            0x08 => b"\\b",
            0x0c => b"\\f",
            0..=0x1f => {
                out.extend_from_slice(&bytes[start..i]);
                out.extend_from_slice(&[
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX[(b >> 4) as usize],
                    HEX[(b & 15) as usize],
                ]);
                start = i + 1;
                continue;
            }
            _ => continue,
        };
        out.extend_from_slice(&bytes[start..i]);
        out.extend_from_slice(esc);
        start = i + 1;
    }
    out.extend_from_slice(&bytes[start..]);
}

/// Appends `s` as a JSON string.
pub fn string_into(out: &mut Vec<u8>, s: &str) {
    out.push(b'"');
    escape_into(out, s);
    out.push(b'"');
}

/// Appends a decimal number.
pub fn u64_into(out: &mut Vec<u8>, mut n: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[i..]);
}

/// Appends a signed decimal number.
pub fn i64_into(out: &mut Vec<u8>, n: i64) {
    if n < 0 {
        out.push(b'-');
    }
    u64_into(out, n.unsigned_abs());
}

/// Writes the members of one JSON object. Members with empty/zero/false values can be skipped
/// with the `*_nz` methods, which is what proto3 JSON does.
pub struct Obj<'a> {
    out: &'a mut Vec<u8>,
    first: bool,
}

impl<'a> Obj<'a> {
    /// Opens an object.
    pub fn begin(out: &'a mut Vec<u8>) -> Self {
        out.push(b'{');
        Self { out, first: true }
    }

    fn key(&mut self, key: &str) {
        if !self.first {
            self.out.push(b',');
        }
        self.first = false;
        string_into(self.out, key);
        self.out.push(b':');
    }

    pub fn str(&mut self, key: &str, value: &str) -> &mut Self {
        self.key(key);
        string_into(self.out, value);
        self
    }

    /// A string member, omitted when empty.
    pub fn str_nz(&mut self, key: &str, value: &str) -> &mut Self {
        if !value.is_empty() {
            self.str(key, value);
        }
        self
    }

    pub fn u64(&mut self, key: &str, value: u64) -> &mut Self {
        self.key(key);
        u64_into(self.out, value);
        self
    }

    /// A number member, omitted when zero.
    pub fn u64_nz(&mut self, key: &str, value: u64) -> &mut Self {
        if value != 0 {
            self.u64(key, value);
        }
        self
    }

    pub fn i64(&mut self, key: &str, value: i64) -> &mut Self {
        self.key(key);
        i64_into(self.out, value);
        self
    }

    /// A 64-bit integer the proto3 JSON way: a decimal string. Omitted when zero.
    pub fn u64_str_nz(&mut self, key: &str, value: u64) -> &mut Self {
        if value != 0 {
            self.key(key);
            self.out.push(b'"');
            u64_into(self.out, value);
            self.out.push(b'"');
        }
        self
    }

    pub fn bool(&mut self, key: &str, value: bool) -> &mut Self {
        self.key(key);
        self.out
            .extend_from_slice(if value { b"true" } else { b"false" });
        self
    }

    /// A boolean member, omitted when false.
    pub fn bool_nz(&mut self, key: &str, value: bool) -> &mut Self {
        if value {
            self.bool(key, true);
        }
        self
    }

    /// A member whose value is written by `f` (an object, array or pre-rendered JSON).
    pub fn with(&mut self, key: &str, f: impl FnOnce(&mut Vec<u8>)) -> &mut Self {
        self.key(key);
        f(self.out);
        self
    }

    /// A nested object.
    pub fn obj(&mut self, key: &str, f: impl FnOnce(&mut Obj<'_>)) -> &mut Self {
        self.key(key);
        let mut inner = Obj::begin(self.out);
        f(&mut inner);
        inner.end();
        self
    }

    /// Closes the object.
    pub fn end(self) {
        self.out.push(b'}');
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use alloc::string::ToString;
    use alloc::vec;

    #[derive(Default)]
    struct Trace(String);

    impl JsonHandler for Trace {
        fn begin_object(&mut self) {
            self.0.push('{');
        }
        fn end_object(&mut self) {
            self.0.push('}');
        }
        fn begin_array(&mut self) {
            self.0.push('[');
        }
        fn end_array(&mut self) {
            self.0.push(']');
        }
        fn key(&mut self, key: &str) {
            self.0.push_str(&format!("k({key})"));
        }
        fn string_begin(&mut self) {
            self.0.push_str("s(");
        }
        fn string_chunk(&mut self, chunk: &str) {
            assert!(!chunk.is_empty());
            self.0.push_str(chunk);
        }
        fn string_end(&mut self) {
            self.0.push(')');
        }
        fn number(&mut self, text: &str) {
            self.0.push_str(&format!("n({text})"));
        }
        fn boolean(&mut self, value: bool) {
            self.0.push_str(if value { "T" } else { "F" });
        }
        fn null(&mut self) {
            self.0.push('N');
        }
    }

    fn trace(doc: &[u8], piece: usize) -> Result<String, JsonError> {
        let mut t = Trace::default();
        let mut p = JsonParser::new();
        for chunk in doc.chunks(piece.max(1)) {
            p.feed(chunk, &mut t)?;
        }
        p.finish(&mut t)?;
        Ok(t.0)
    }

    #[test]
    fn events_are_independent_of_the_split() {
        let doc = r#" {"a": [1, -2.5e3, true, false, null, "x\ny"], "b": {"c": "é\u00e9\ud83d\ude00 ok", "": {}}, "d": []} "#;
        let want = "{k(a)[n(1)n(-2.5e3)TFNs(x\ny)]k(b){k(c)s(éé😀 ok)k(){}}k(d)[]}";
        for piece in 1..doc.len() + 1 {
            assert_eq!(
                trace(doc.as_bytes(), piece).as_deref(),
                Ok(want),
                "piece size {piece}"
            );
        }
    }

    #[test]
    fn top_level_scalars() {
        assert_eq!(trace(b"42", 1).as_deref(), Ok("n(42)"));
        assert_eq!(trace(b"\"hi\"", 2).as_deref(), Ok("s(hi)"));
        assert_eq!(trace(b" null ", 3).as_deref(), Ok("N"));
    }

    #[test]
    fn errors() {
        for bad in [
            "",
            "{",
            "[1,",
            "{\"a\"}",
            "{\"a\":}",
            "[1 2]",
            "tru",
            "truth",
            "{]",
            "1 2",
            "\"\\x\"",
            "\"\\u12g4\"",
            "}",
            "{,}",
            "[,]",
        ] {
            assert!(trace(bad.as_bytes(), 1).is_err(), "{bad:?} must be refused");
            assert!(
                trace(bad.as_bytes(), 100).is_err(),
                "{bad:?} must be refused"
            );
        }
        let deep = "[".repeat(65);
        assert_eq!(trace(deep.as_bytes(), 7), Err(JsonError::TooDeep));
    }

    #[test]
    fn broken_utf8_and_surrogates_are_repaired() {
        assert_eq!(trace(b"\"a\xffb\"", 1).as_deref(), Ok("s(a\u{FFFD}b)"));
        assert_eq!(trace(b"\"a\xe2\x82\"", 1).as_deref(), Ok("s(a\u{FFFD})"));
        assert_eq!(trace(br#""\ud83dx""#, 1).as_deref(), Ok("s(\u{FFFD}x)"));
        assert_eq!(trace(br#""\ude00""#, 3).as_deref(), Ok("s(\u{FFFD})"));
        assert_eq!(trace(br#""\ud83d\n""#, 3).as_deref(), Ok("s(\u{FFFD}\n)"));
    }

    #[test]
    fn long_keys_are_cut() {
        let key = "k".repeat(100);
        let doc = format!("{{\"{key}\": 1}}");
        let got = trace(doc.as_bytes(), 9).unwrap();
        assert_eq!(got, format!("{{k({})n(1)}}", "k".repeat(KEY_MAX)));
    }

    #[test]
    fn extract_flat() {
        let doc = br#"{"accessToken":"abc","n":12.5,"nested":{"accessToken":"no"},"flag":true,"z":null,"list":["accessToken"]}"#;
        let got = extract(
            doc,
            &["accessToken", "n", "flag", "z", "missing", "nested"],
            64,
        )
        .unwrap();
        assert_eq!(got[0], Some(Scalar::Str("abc".into())));
        assert_eq!(got[1].as_ref().and_then(Scalar::as_f64), Some(12.5));
        assert_eq!(got[2], Some(Scalar::Bool(true)));
        assert_eq!(got[3], Some(Scalar::Null));
        assert_eq!(got[4], None);
        assert_eq!(got[5], None);
        let cut = extract(br#"{"a":"0123456789"}"#, &["a"], 4).unwrap();
        assert_eq!(cut[0], Some(Scalar::Str("0123".into())));
    }

    #[test]
    fn writer() {
        let mut out = Vec::new();
        let mut o = Obj::begin(&mut out);
        o.str("a", "x\"y\\\n\u{1}é")
            .u64("n", 7)
            .u64_nz("zero", 0)
            .bool_nz("no", false)
            .bool("yes", true)
            .u64_str_nz("big", 30);
        o.obj("inner", |i| {
            i.i64("neg", -5);
        });
        o.with("raw", |out| out.extend_from_slice(b"[1]"));
        o.end();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            r#"{"a":"x\"y\\\n\u0001é","n":7,"yes":true,"big":"30","inner":{"neg":-5},"raw":[1]}"#
        );
        let mut n = vec![];
        u64_into(&mut n, u64::MAX);
        assert_eq!(n, u64::MAX.to_string().as_bytes());
    }

    #[test]
    fn escaped_strings_round_trip() {
        let samples = [
            "",
            "plain",
            "tab\there",
            "quote\" back\\ slash/",
            "\u{0}\u{1f}\u{7f}",
            "мир 😀 \u{2028}",
        ];
        for s in samples {
            let mut out = Vec::new();
            string_into(&mut out, s);
            assert_eq!(trace(&out, 3).unwrap(), format!("s({s})"));
        }
    }
}
