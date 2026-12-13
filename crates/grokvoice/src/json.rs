//! A streaming JSON tokenizer for messages that must not be held in memory as a whole.
//!
//! Pull style and sans-IO: [`Tokenizer::feed`] consumes input up to the next token and returns
//! it. String values are handed out in pieces as they arrive (slices of the input, so a large
//! base64 string costs no copy); keys and numbers are small and assembled internally.
//! State: about 120 bytes, no allocation, nesting up to 64 levels.

use core::fmt;

use crate::net::FixedStr;

/// Keys longer than this are cut (no key this crate looks for is longer).
pub const KEY_MAX: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonError {
    /// Not JSON.
    Syntax,
    /// More than 64 nested containers.
    TooDeep,
    /// The message ended inside a value.
    Incomplete,
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            JsonError::Syntax => "json: syntax error",
            JsonError::TooDeep => "json: nesting too deep",
            JsonError::Incomplete => "json: incomplete document",
        })
    }
}

#[cfg(feature = "std")]
impl std::error::Error for JsonError {}

/// A token. It borrows nothing, so that a caller can keep feeding in a loop and hand pieces of
/// the *input* out: string pieces are given as a range of the input slice or, for the few
/// bytes an escape sequence decodes to, inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Token {
    ObjectStart,
    ObjectEnd,
    ArrayStart,
    ArrayEnd,
    /// A complete object key: read it with [`Tokenizer::key`] (unescaped; cut at [`KEY_MAX`]).
    Key,
    /// A string value begins (its opening quote was read).
    StrStart,
    /// A piece of a string value: `input[start..end]` of the slice passed to `feed`. Plain
    /// UTF-8 bytes; a piece may end inside a character.
    Str {
        start: usize,
        end: usize,
    },
    /// A piece of a string value that came from an escape sequence.
    StrChar(Piece),
    /// The string value is complete.
    StrEnd,
    /// A number: read it with [`Tokenizer::number`] (as written; cut at 32 bytes).
    Num,
    Bool(bool),
    Null,
}

/// Up to four bytes (one unescaped character).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Piece {
    bytes: [u8; 4],
    len: u8,
}

impl Piece {
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum St {
    /// A value must follow.
    Value,
    /// After `[`: a value or `]`.
    ArrayFirst,
    /// After `{`: a key or `}`.
    ObjectFirst,
    /// After `,` in an object: a key.
    KeyStart,
    InKey,
    /// After a key: `:`.
    Colon,
    InString,
    InNumber,
    /// Inside `true` / `false` / `null`: index of the literal and position in it.
    Literal(u8, u8),
    /// After a value: `,` or the end of the container.
    AfterValue,
    /// The top-level value is complete.
    Done,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Esc {
    None,
    Backslash,
    /// Inside `\uXXXX`: digits read, value so far.
    Hex(u8, u16),
}

const LITERALS: [&[u8]; 3] = [b"true", b"false", b"null"];

pub struct Tokenizer {
    st: St,
    esc: Esc,
    /// High surrogate waiting for its low half (0: none).
    hi: u16,
    /// One bit per nesting level, innermost in bit 0: 1 = object, 0 = array.
    stack: u64,
    depth: u8,
    key: FixedStr<KEY_MAX>,
    num: FixedStr<32>,
    scratch: [u8; 4],
}

impl Default for Tokenizer {
    fn default() -> Self {
        Self::new()
    }
}

impl Tokenizer {
    pub const fn new() -> Self {
        Self {
            st: St::Value,
            esc: Esc::None,
            hi: 0,
            stack: 0,
            depth: 0,
            key: FixedStr::new(),
            num: FixedStr::new(),
            scratch: [0; 4],
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Nesting depth: 0 outside the top-level container.
    pub fn depth(&self) -> usize {
        self.depth as usize
    }

    /// `true` once the top-level value is complete.
    pub fn is_done(&self) -> bool {
        self.st == St::Done
    }

    /// `true` while inside a string value (the next tokens are `Str` pieces or `StrEnd`).
    pub fn in_string(&self) -> bool {
        self.st == St::InString
    }

    /// End of the document: an error unless exactly one value was read.
    pub fn finish(&self) -> Result<(), JsonError> {
        match self.st {
            St::Done => Ok(()),
            St::InNumber if self.depth == 0 => Ok(()),
            _ => Err(JsonError::Incomplete),
        }
    }

    fn in_object(&self) -> bool {
        self.stack & 1 == 1
    }

    fn push(&mut self, object: bool) -> Result<(), JsonError> {
        if self.depth == 64 {
            return Err(JsonError::TooDeep);
        }
        self.stack = (self.stack << 1) | u64::from(object);
        self.depth += 1;
        Ok(())
    }

    fn pop(&mut self) {
        self.stack >>= 1;
        self.depth -= 1;
        self.st = if self.depth == 0 {
            St::Done
        } else {
            St::AfterValue
        };
    }

    fn value_done(&mut self) {
        self.st = if self.depth == 0 {
            St::Done
        } else {
            St::AfterValue
        };
    }

    /// The key of the last [`Token::Key`].
    pub fn key(&self) -> &str {
        self.key.as_str()
    }

    /// The text of the last [`Token::Num`].
    pub fn number(&self) -> &str {
        self.num.as_str()
    }

    fn piece(&self, n: usize) -> Token {
        Token::StrChar(Piece {
            bytes: self.scratch,
            len: n as u8,
        })
    }

    /// Consumes input up to and including the next token. `(n, None)`: all `n == input.len()`
    /// bytes were consumed and no token is complete.
    pub fn feed(&mut self, input: &[u8]) -> Result<(usize, Option<Token>), JsonError> {
        let mut pos = 0;
        while pos < input.len() {
            let c = input[pos];
            match self.st {
                St::Value | St::ArrayFirst => {
                    pos += 1;
                    match c {
                        b' ' | b'\t' | b'\n' | b'\r' => {}
                        b'{' => {
                            self.push(true)?;
                            self.st = St::ObjectFirst;
                            return Ok((pos, Some(Token::ObjectStart)));
                        }
                        b'[' => {
                            self.push(false)?;
                            self.st = St::ArrayFirst;
                            return Ok((pos, Some(Token::ArrayStart)));
                        }
                        b']' if self.st == St::ArrayFirst => {
                            self.pop();
                            return Ok((pos, Some(Token::ArrayEnd)));
                        }
                        b'"' => {
                            self.st = St::InString;
                            self.esc = Esc::None;
                            self.hi = 0;
                            return Ok((pos, Some(Token::StrStart)));
                        }
                        b't' => self.st = St::Literal(0, 1),
                        b'f' => self.st = St::Literal(1, 1),
                        b'n' => self.st = St::Literal(2, 1),
                        b'-' | b'0'..=b'9' => {
                            self.num.clear();
                            self.num.push_bytes(&[c]);
                            self.st = St::InNumber;
                        }
                        _ => return Err(JsonError::Syntax),
                    }
                }
                St::ObjectFirst | St::KeyStart => {
                    pos += 1;
                    match c {
                        b' ' | b'\t' | b'\n' | b'\r' => {}
                        b'"' => {
                            self.key.clear();
                            self.st = St::InKey;
                            self.esc = Esc::None;
                            self.hi = 0;
                        }
                        b'}' if self.st == St::ObjectFirst => {
                            self.pop();
                            return Ok((pos, Some(Token::ObjectEnd)));
                        }
                        _ => return Err(JsonError::Syntax),
                    }
                }
                St::Colon => {
                    pos += 1;
                    match c {
                        b' ' | b'\t' | b'\n' | b'\r' => {}
                        b':' => self.st = St::Value,
                        _ => return Err(JsonError::Syntax),
                    }
                }
                St::AfterValue => {
                    pos += 1;
                    match c {
                        b' ' | b'\t' | b'\n' | b'\r' => {}
                        b',' => {
                            self.st = if self.in_object() {
                                St::KeyStart
                            } else {
                                St::Value
                            }
                        }
                        b'}' if self.in_object() => {
                            self.pop();
                            return Ok((pos, Some(Token::ObjectEnd)));
                        }
                        b']' if !self.in_object() => {
                            self.pop();
                            return Ok((pos, Some(Token::ArrayEnd)));
                        }
                        _ => return Err(JsonError::Syntax),
                    }
                }
                St::Done => {
                    pos += 1;
                    if !matches!(c, b' ' | b'\t' | b'\n' | b'\r') {
                        return Err(JsonError::Syntax);
                    }
                }
                St::Literal(which, at) => {
                    let lit = LITERALS[which as usize];
                    if c != lit[at as usize] {
                        return Err(JsonError::Syntax);
                    }
                    pos += 1;
                    if at as usize + 1 == lit.len() {
                        self.value_done();
                        return Ok((
                            pos,
                            Some(match which {
                                0 => Token::Bool(true),
                                1 => Token::Bool(false),
                                _ => Token::Null,
                            }),
                        ));
                    }
                    self.st = St::Literal(which, at + 1);
                }
                St::InNumber => {
                    if matches!(c, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') {
                        self.num.push_bytes(&[c]);
                        pos += 1;
                    } else {
                        // The delimiter is not consumed: it is looked at again as structure.
                        self.value_done();
                        return Ok((pos, Some(Token::Num)));
                    }
                }
                St::InKey | St::InString => {
                    let is_key = self.st == St::InKey;
                    if self.esc != Esc::None {
                        pos += 1;
                        if let Some(n) = self.escape(c)? {
                            if is_key {
                                self.key.push_bytes(&self.scratch[..n]);
                            } else {
                                return Ok((pos, Some(self.piece(n))));
                            }
                        }
                        continue;
                    }
                    // A run of plain bytes.
                    let rest = &input[pos..];
                    let run = plain_run(rest);
                    if run > 0 {
                        if self.hi != 0 {
                            // A high surrogate that no low surrogate followed.
                            self.hi = 0;
                            self.scratch[..3].copy_from_slice("\u{FFFD}".as_bytes());
                            if is_key {
                                self.key.push_bytes(&self.scratch[..3]);
                            } else {
                                return Ok((pos, Some(self.piece(3))));
                            }
                        }
                        if is_key {
                            self.key.push_bytes(&rest[..run]);
                            pos += run;
                            continue;
                        }
                        return Ok((
                            pos + run,
                            Some(Token::Str {
                                start: pos,
                                end: pos + run,
                            }),
                        ));
                    }
                    pos += 1;
                    if c == b'\\' {
                        self.esc = Esc::Backslash;
                        continue;
                    }
                    // Closing quote.
                    self.hi = 0;
                    if is_key {
                        self.st = St::Colon;
                        return Ok((pos, Some(Token::Key)));
                    }
                    self.value_done();
                    return Ok((pos, Some(Token::StrEnd)));
                }
            }
        }
        Ok((pos, None))
    }

    /// One byte of an escape sequence. `Some(n)`: `scratch[..n]` holds decoded bytes.
    fn escape(&mut self, c: u8) -> Result<Option<usize>, JsonError> {
        match self.esc {
            Esc::None => Ok(None),
            Esc::Backslash => {
                self.esc = Esc::None;
                let decoded = match c {
                    b'"' => b'"',
                    b'\\' => b'\\',
                    b'/' => b'/',
                    b'b' => 0x08,
                    b'f' => 0x0C,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'u' => {
                        self.esc = Esc::Hex(0, 0);
                        return Ok(None);
                    }
                    _ => return Err(JsonError::Syntax),
                };
                if self.hi != 0 {
                    // Lone high surrogate before another escape: replace it, keep this one
                    // simple by dropping the surrogate (cannot emit two pieces at once).
                    self.hi = 0;
                }
                self.scratch[0] = decoded;
                Ok(Some(1))
            }
            Esc::Hex(n, acc) => {
                let d = (c as char).to_digit(16).ok_or(JsonError::Syntax)? as u16;
                let acc = (acc << 4) | d;
                if n < 3 {
                    self.esc = Esc::Hex(n + 1, acc);
                    return Ok(None);
                }
                self.esc = Esc::None;
                let ch = match acc {
                    0xD800..=0xDBFF => {
                        self.hi = acc;
                        return Ok(None);
                    }
                    0xDC00..=0xDFFF => {
                        let hi = core::mem::take(&mut self.hi);
                        if hi == 0 {
                            '\u{FFFD}'
                        } else {
                            let cp = 0x10000
                                + ((u32::from(hi) - 0xD800) << 10)
                                + (u32::from(acc) - 0xDC00);
                            char::from_u32(cp).unwrap_or('\u{FFFD}')
                        }
                    }
                    _ => {
                        self.hi = 0;
                        char::from_u32(u32::from(acc)).unwrap_or('\u{FFFD}')
                    }
                };
                Ok(Some(ch.encode_utf8(&mut self.scratch).len()))
            }
        }
    }
}

/// Writes `s` as the inside of a JSON string (without the quotes) through `emit`.
pub(crate) fn escape_into(s: &str, emit: &mut dyn FnMut(&[u8])) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: Option<&[u8]> = match b {
            b'"' => Some(b"\\\""),
            b'\\' => Some(b"\\\\"),
            b'\n' => Some(b"\\n"),
            b'\r' => Some(b"\\r"),
            b'\t' => Some(b"\\t"),
            0..=0x1F => None,
            _ => continue,
        };
        emit(&bytes[start..i]);
        match esc {
            Some(e) => emit(e),
            None => emit(&[
                b'\\',
                b'u',
                b'0',
                b'0',
                HEX[(b >> 4) as usize],
                HEX[(b & 15) as usize],
            ]),
        }
        start = i + 1;
    }
    emit(&bytes[start..]);
}

/// Bytes of `s` before its first `"` or `\\` (all of them if there is none): the run of plain
/// bytes in a string. Four bytes at a time (a call's audio is 64 kB strings of base64), written
/// with plain arithmetic so that it needs no inlining at any optimisation level.
fn plain_run(s: &[u8]) -> usize {
    const ONES: u32 = 0x0101_0101;
    const HIGH: u32 = 0x8080_8080;
    let n = s.len();
    let mut i = 0;
    while i + 4 <= n {
        let w = u32::from_le_bytes([s[i], s[i + 1], s[i + 2], s[i + 3]]);
        // a zero byte in `w ^ c` is a byte equal to `c` (exact as a "somewhere in the word")
        let q = w ^ 0x2222_2222;
        let b = w ^ 0x5c5c_5c5c;
        if ((q.wrapping_sub(ONES) & !q) | (b.wrapping_sub(ONES) & !b)) & HIGH != 0 {
            break;
        }
        i += 4;
    }
    while i < n && s[i] != b'"' && s[i] != b'\\' {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {

    #[test]
    fn plain_run_finds_the_first_quote_or_backslash() {
        let mut x = 7u32;
        for len in 0..80 {
            for _ in 0..50 {
                let v: std::vec::Vec<u8> = (0..len)
                    .map(|_| {
                        x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                        match (x >> 16) % 40 {
                            0 => b'"',
                            1 => b'\\',
                            2 => 0xa2,
                            3 => 0x22 ^ 0x80,
                            n => b'A' + n as u8,
                        }
                    })
                    .collect();
                let want = v
                    .iter()
                    .position(|&b| b == b'"' || b == b'\\')
                    .unwrap_or(len);
                assert_eq!(super::plain_run(&v), want, "{v:?}");
            }
        }
    }
    use super::*;
    use std::string::String;
    use std::vec::Vec;

    /// Renders the token stream in a compact text form.
    pub(crate) fn dump(doc: &[u8], chunk: usize) -> Result<String, JsonError> {
        let mut tok = Tokenizer::new();
        let mut out = String::new();
        let mut cur: Vec<u8> = Vec::new();
        for piece in doc.chunks(chunk.max(1)) {
            let mut rest = piece;
            while !rest.is_empty() {
                let fed = rest;
                let (n, token) = tok.feed(fed)?;
                rest = &rest[n..];
                match token {
                    None => {}
                    Some(Token::ObjectStart) => out.push('{'),
                    Some(Token::ObjectEnd) => out.push('}'),
                    Some(Token::ArrayStart) => out.push('['),
                    Some(Token::ArrayEnd) => out.push(']'),
                    Some(Token::Key) => out.push_str(&std::format!("k({})", tok.key())),
                    Some(Token::StrStart) => assert!(tok.in_string()),
                    Some(Token::Str { start, end }) => cur.extend_from_slice(&fed[start..end]),
                    Some(Token::StrChar(p)) => cur.extend_from_slice(p.as_bytes()),
                    Some(Token::StrEnd) => out.push_str(&std::format!(
                        "s({})",
                        String::from_utf8(std::mem::take(&mut cur)).unwrap()
                    )),
                    Some(Token::Num) => out.push_str(&std::format!("n({})", tok.number())),
                    Some(Token::Bool(b)) => out.push_str(&std::format!("b({b})")),
                    Some(Token::Null) => out.push_str("null"),
                }
            }
        }
        tok.finish()?;
        Ok(out)
    }

    #[test]
    fn tokens_at_every_split() {
        let doc = br#" {"type":"a.b","n":-12.5e3,"t":true,"f":false,"z":null,"arr":[1,[],{}, "x\n\"\\\/\u00e9\ud83d\ude00"],"o":{"k":"v"},"e":""} "#;
        let want = "{k(type)s(a.b)k(n)n(-12.5e3)k(t)b(true)k(f)b(false)k(z)nullk(arr)[n(1)[]{}s(x\n\"\\/é😀)]k(o){k(k)s(v)}k(e)s()}";
        for chunk in 1..=doc.len() {
            assert_eq!(dump(doc, chunk).unwrap(), want, "chunk {chunk}");
        }
    }

    #[test]
    fn scalars_and_errors() {
        assert_eq!(dump(b"42", 1).unwrap(), "");
        assert_eq!(dump(b"42 ", 1).unwrap(), "n(42)");
        assert_eq!(dump(b"\"s\"", 1).unwrap(), "s(s)");
        assert_eq!(
            dump(b"[\"\\ud83dx\",\"\\udc00\"]", 3).unwrap(),
            "[s(\u{FFFD}x)s(\u{FFFD})]"
        );
        for bad in [
            &b"{"[..],
            b"[1,",
            b"{\"a\"}",
            b"{\"a\":}",
            b"[1 2]",
            b"tru",
            b"{} x",
            b"{\"a\":1,}",
            b"[}",
            b"\"\\x\"",
            b"\"\\u12g4\"",
            b"nul!",
            b"\"open",
        ] {
            assert!(dump(bad, 2).is_err(), "{:?}", core::str::from_utf8(bad));
        }
        let deep_ok: Vec<u8> = core::iter::repeat_n(b'[', 64)
            .chain(core::iter::repeat_n(b']', 64))
            .collect();
        assert!(dump(&deep_ok, 5).is_ok());
        let too_deep: Vec<u8> = core::iter::repeat_n(b'[', 65).collect();
        assert_eq!(dump(&too_deep, 5), Err(JsonError::TooDeep));
    }

    #[test]
    fn long_keys_are_cut() {
        let key = "k".repeat(100);
        let doc = std::format!("{{\"{key}\":1}}");
        assert_eq!(
            dump(doc.as_bytes(), 7).unwrap(),
            std::format!("{{k({})n(1)}}", "k".repeat(KEY_MAX))
        );
    }

    #[test]
    fn escaping() {
        let mut out = Vec::new();
        escape_into("a\"b\\c\nd\u{1}é", &mut |b| out.extend_from_slice(b));
        assert_eq!(out, "a\\\"b\\\\c\\nd\\u0001é".as_bytes());
    }
}
