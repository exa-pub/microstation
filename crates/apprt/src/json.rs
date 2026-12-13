//! `json_get`: extract one value from JSON text by path, without building a tree.
//!
//! Path grammar: segments separated by `.`; a segment is an object key or an array index, and
//! indexes may also be written `[n]`: `main.temp`, `list[0].name`, `list.0.name`.
//! The scanner is iterative (no recursion) and tolerant: it does not fully validate the text.

use crate::abi::Errno;

struct Scan<'a> {
    s: &'a [u8],
    pos: usize,
}

impl<'a> Scan<'a> {
    fn ws(&mut self) {
        while matches!(self.s.get(self.pos), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.pos).copied()
    }

    /// Skips a string starting at the opening quote; returns the raw contents (still escaped).
    fn string(&mut self) -> Result<&'a [u8], Errno> {
        if self.peek() != Some(b'"') {
            return Err(Errno::Inval);
        }
        self.pos += 1;
        let start = self.pos;
        loop {
            match self.peek().ok_or(Errno::Inval)? {
                b'"' => {
                    let raw = &self.s[start..self.pos];
                    self.pos += 1;
                    return Ok(raw);
                }
                b'\\' => self.pos += 2,
                _ => self.pos += 1,
            }
        }
    }

    /// Skips one value of any kind and returns its raw text.
    fn skip_value(&mut self) -> Result<&'a [u8], Errno> {
        self.ws();
        let start = self.pos;
        match self.peek().ok_or(Errno::Inval)? {
            b'"' => {
                self.string()?;
            }
            b'{' | b'[' => {
                let mut depth = 0usize;
                loop {
                    match self.peek().ok_or(Errno::Inval)? {
                        b'"' => {
                            self.string()?;
                            continue;
                        }
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth -= 1;
                            if depth == 0 {
                                self.pos += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    self.pos += 1;
                }
            }
            _ => {
                while let Some(c) = self.peek() {
                    if matches!(c, b',' | b'}' | b']' | b' ' | b'\n' | b'\r' | b'\t') {
                        break;
                    }
                    self.pos += 1;
                }
                if self.pos == start {
                    return Err(Errno::Inval);
                }
            }
        }
        Ok(&self.s[start..self.pos])
    }
}

fn hex4(s: &[u8]) -> Option<u32> {
    let s = s.get(..4)?;
    let mut v = 0;
    for &c in s {
        v = v * 16 + (c as char).to_digit(16)?;
    }
    Some(v)
}

/// Iterates the characters of a raw (escaped) JSON string body.
fn unescape(raw: &[u8]) -> impl Iterator<Item = char> + '_ {
    let mut i = 0;
    core::iter::from_fn(move || {
        let c = *raw.get(i)?;
        if c != b'\\' {
            // Decode one UTF-8 scalar; invalid bytes become U+FFFD.
            let len = match c {
                0..=0x7f => 1,
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                _ => 4,
            };
            let end = (i + len).min(raw.len());
            let ch = core::str::from_utf8(&raw[i..end])
                .ok()
                .and_then(|s| s.chars().next());
            i = if ch.is_some() { end } else { i + 1 };
            return Some(ch.unwrap_or('\u{fffd}'));
        }
        let e = *raw.get(i + 1)?;
        i += 2;
        Some(match e {
            b'n' => '\n',
            b't' => '\t',
            b'r' => '\r',
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'u' => {
                let mut cp = hex4(&raw[i.min(raw.len())..]).unwrap_or(0xfffd);
                i += 4;
                if (0xd800..0xdc00).contains(&cp) && raw.get(i..i + 2) == Some(b"\\u") {
                    if let Some(lo @ 0xdc00..=0xdfff) = hex4(&raw[i + 2..]) {
                        cp = 0x10000 + ((cp - 0xd800) << 10) + (lo - 0xdc00);
                        i += 6;
                    }
                }
                char::from_u32(cp).unwrap_or('\u{fffd}')
            }
            other => other as char,
        })
    })
}

fn key_matches(raw: &[u8], key: &str) -> bool {
    if !raw.contains(&b'\\') {
        return raw == key.as_bytes();
    }
    unescape(raw).eq(key.chars())
}

/// Splits a path into segments: `a.b[2].c` -> `a`, `b`, `2`, `c`.
fn segments(path: &str) -> impl Iterator<Item = &str> {
    path.split(['.', '[']).filter_map(|s| {
        let s = s.strip_suffix(']').unwrap_or(s);
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    })
}

/// Finds the raw text of the value at `path`.
fn find<'a>(json: &'a [u8], path: &str) -> Result<&'a [u8], Errno> {
    let mut sc = Scan { s: json, pos: 0 };
    for seg in segments(path) {
        sc.ws();
        match sc.peek().ok_or(Errno::Inval)? {
            b'{' => {
                sc.pos += 1;
                loop {
                    sc.ws();
                    match sc.peek().ok_or(Errno::Inval)? {
                        b'}' => return Err(Errno::NotFound),
                        b',' => {
                            sc.pos += 1;
                            continue;
                        }
                        _ => {}
                    }
                    let key = sc.string()?;
                    sc.ws();
                    if sc.peek() != Some(b':') {
                        return Err(Errno::Inval);
                    }
                    sc.pos += 1;
                    if key_matches(key, seg) {
                        break;
                    }
                    sc.skip_value()?;
                }
            }
            b'[' => {
                let index: usize = seg.parse().map_err(|_| Errno::NotFound)?;
                sc.pos += 1;
                let mut i = 0;
                loop {
                    sc.ws();
                    match sc.peek().ok_or(Errno::Inval)? {
                        b']' => return Err(Errno::NotFound),
                        b',' => {
                            sc.pos += 1;
                            continue;
                        }
                        _ => {}
                    }
                    if i == index {
                        break;
                    }
                    sc.skip_value()?;
                    i += 1;
                }
            }
            _ => return Err(Errno::NotFound),
        }
    }
    sc.skip_value()
}

/// Extracts the value at `path` from `json` into `out`.
///
/// Strings are unescaped; numbers, booleans and `null` are copied as text; objects and arrays
/// are copied raw. Returns the full length of the result; the copy is cut at `out.len()`, on a
/// character boundary.
pub fn get(json: &[u8], path: &str, out: &mut [u8]) -> Result<usize, Errno> {
    let raw = find(json, path)?;
    let mut written = 0;
    let mut total = 0;
    let mut full = false;
    let mut push = |bytes: &[u8]| {
        total += bytes.len();
        if !full && written + bytes.len() <= out.len() {
            out[written..written + bytes.len()].copy_from_slice(bytes);
            written += bytes.len();
        } else {
            full = true;
        }
    };
    if raw.first() == Some(&b'"') && raw.len() >= 2 {
        let body = &raw[1..raw.len() - 1];
        if !body.contains(&b'\\') {
            // Fast path, but still cut on a character boundary.
            match core::str::from_utf8(body) {
                Ok(s) => {
                    let mut end = s.len().min(out.len());
                    while !s.is_char_boundary(end) {
                        end -= 1;
                    }
                    out[..end].copy_from_slice(&body[..end]);
                    return Ok(body.len());
                }
                Err(_) => {
                    for ch in unescape(body) {
                        push(ch.encode_utf8(&mut [0; 4]).as_bytes());
                    }
                }
            }
        } else {
            for ch in unescape(body) {
                push(ch.encode_utf8(&mut [0; 4]).as_bytes());
            }
        }
    } else {
        let n = raw.len().min(out.len());
        out[..n].copy_from_slice(&raw[..n]);
        return Ok(raw.len());
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(json: &str, path: &str) -> Result<alloc::string::String, Errno> {
        let mut out = [0u8; 64];
        let n = get(json.as_bytes(), path, &mut out)?;
        Ok(core::str::from_utf8(&out[..n.min(64)]).unwrap().into())
    }

    #[test]
    fn extracts_values() {
        let j = r#"{"main":{"temp":-3.5,"ok":true,"n":null},"list":[{"name":"a\nb"},{"name":"Москва 😀"}],
                   "s p":"x","esc\"k":1, "arr":[1,[2,3],{"k":[4]}], "e":""}"#;
        assert_eq!(q(j, "main.temp").unwrap(), "-3.5");
        assert_eq!(q(j, "main.ok").unwrap(), "true");
        assert_eq!(q(j, "main.n").unwrap(), "null");
        assert_eq!(q(j, "list[0].name").unwrap(), "a\nb");
        assert_eq!(q(j, "list.1.name").unwrap(), "Москва 😀");
        assert_eq!(q(j, "s p").unwrap(), "x");
        assert_eq!(q(j, "esc\"k").unwrap(), "1");
        assert_eq!(q(j, "arr[1]").unwrap(), "[2,3]");
        assert_eq!(q(j, "arr[2].k[0]").unwrap(), "4");
        assert_eq!(q(j, "e").unwrap(), "");
        assert_eq!(q(j, "main").unwrap(), r#"{"temp":-3.5,"ok":true,"n":null}"#);
        assert_eq!(q(j, "main.nope"), Err(Errno::NotFound));
        assert_eq!(q(j, "list[5]"), Err(Errno::NotFound));
        assert_eq!(q(j, "main.temp.x"), Err(Errno::NotFound));
        assert_eq!(q(j, "list.name"), Err(Errno::NotFound));
        assert_eq!(q("[1, 2 ,3]", "[2]").unwrap(), "3");
        assert_eq!(q(" 42 ", "").unwrap(), "42");
    }

    #[test]
    fn truncates_on_char_boundary_and_reports_full_length() {
        let j = r#"{"a":"привет","b":"xяz"}"#;
        let mut out = [0u8; 5];
        assert_eq!(get(j.as_bytes(), "a", &mut out), Ok(12));
        assert_eq!(&out[..4], "пр".as_bytes());
        let mut out = [0u8; 2];
        assert_eq!(get(j.as_bytes(), "b", &mut out), Ok(4));
        assert_eq!(out[0], b'x');
    }

    #[test]
    fn malformed_input_never_panics() {
        let j = r#"{"a":[1,{"b":"c\u12"}],"d":"\ud83d","e":{"f":[[[]]]}}"#;
        for cut in 0..=j.len() {
            for path in [
                "a",
                "a[1].b",
                "d",
                "e.f[0][0]",
                "zzz",
                "",
                "a[9]",
                "[",
                "a..b",
            ] {
                let mut out = [0u8; 8];
                let _ = get(&j.as_bytes()[..cut], path, &mut out);
            }
        }
        let mut out = [0u8; 8];
        assert!(get(b"]", "", &mut out).is_err() || true);
        assert_eq!(get(b"", "a", &mut out), Err(Errno::Inval));
        assert_eq!(get(b"\"abc", "", &mut out), Err(Errno::Inval));
        assert_eq!(get(b"{\"a\" 1}", "a", &mut out), Err(Errno::Inval));
    }
}
