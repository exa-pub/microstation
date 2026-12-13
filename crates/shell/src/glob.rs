//! Shell pattern matching (`*`, `?`, `[...]`, backslash escapes), used for
//! pathname expansion, `case`, `${var%pat}`, `find -name` and `[[ == ]]`.

use alloc::string::String;
use alloc::vec::Vec;

/// True if `pat` contains an unescaped `*`, `?` or `[`.
pub fn has_glob(pat: &str) -> bool {
    let mut esc = false;
    for c in pat.chars() {
        if esc {
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == '*' || c == '?' || c == '[' {
            return true;
        }
    }
    false
}

/// Append `s` to `out`, escaping pattern metacharacters so it matches literally.
pub fn escape_into(out: &mut String, s: &str) {
    for c in s.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
}

/// Remove pattern escapes (the literal text a pattern without wildcards stands for).
pub fn unescape(pat: &str) -> String {
    let mut out = String::with_capacity(pat.len());
    let mut esc = false;
    for c in pat.chars() {
        if esc {
            out.push(c);
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else {
            out.push(c);
        }
    }
    if esc {
        out.push('\\');
    }
    out
}

fn next_char(s: &[u8], i: usize) -> Option<(char, usize)> {
    if i >= s.len() {
        return None;
    }
    let b = s[i];
    let len = if b < 0x80 {
        1
    } else if b >> 5 == 0b110 {
        2
    } else if b >> 4 == 0b1110 {
        3
    } else if b >> 3 == 0b11110 {
        4
    } else {
        1
    };
    let end = (i + len).min(s.len());
    match core::str::from_utf8(&s[i..end]) {
        Ok(st) => st.chars().next().map(|c| (c, end)),
        Err(_) => Some((char::REPLACEMENT_CHARACTER, i + 1)),
    }
}

fn fold(c: char, icase: bool) -> char {
    if icase {
        c.to_lowercase().next().unwrap_or(c)
    } else {
        c
    }
}

fn posix_class(name: &[u8], c: char) -> Option<bool> {
    Some(match name {
        b"alpha" => c.is_alphabetic(),
        b"digit" => c.is_ascii_digit(),
        b"alnum" => c.is_alphanumeric(),
        b"upper" => c.is_uppercase(),
        b"lower" => c.is_lowercase(),
        b"space" => c.is_whitespace(),
        b"blank" => c == ' ' || c == '\t',
        b"punct" => c.is_ascii_punctuation(),
        b"xdigit" => c.is_ascii_hexdigit(),
        b"cntrl" => c.is_control(),
        b"print" => !c.is_control(),
        b"graph" => !c.is_control() && c != ' ',
        _ => return None,
    })
}

/// Match a bracket expression starting at `p[i] == '['`. Returns
/// `(matched, index after the closing bracket)` or `None` if it is not a
/// well-formed bracket expression (then `[` is an ordinary character).
fn match_class(p: &[u8], i: usize, c: char, icase: bool) -> Option<(bool, usize)> {
    let mut j = i + 1;
    let mut negate = false;
    if j < p.len() && (p[j] == b'!' || p[j] == b'^') {
        negate = true;
        j += 1;
    }
    let mut matched = false;
    let mut first = true;
    let c = fold(c, icase);
    loop {
        let (pc, nj) = next_char(p, j)?;
        if pc == ']' && !first {
            return Some((matched != negate, nj));
        }
        first = false;
        if pc == '[' && nj < p.len() && p[nj] == b':' {
            if let Some(end) = find_sub(p, nj + 1, b":]") {
                if let Some(r) = posix_class(&p[nj + 1..end], c) {
                    matched |= r;
                    j = end + 2;
                    continue;
                }
            }
        }
        let (lo, mut nj) = if pc == '\\' {
            next_char(p, nj)?
        } else {
            (pc, nj)
        };
        let mut hi = lo;
        if nj + 1 < p.len() && p[nj] == b'-' && p[nj + 1] != b']' {
            let (h, n2) = next_char(p, nj + 1)?;
            let (h, n2) = if h == '\\' {
                next_char(p, n2)?
            } else {
                (h, n2)
            };
            hi = h;
            nj = n2;
        }
        if fold(lo, icase) <= c && c <= fold(hi, icase) {
            matched = true;
        }
        j = nj;
    }
}

fn find_sub(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from > hay.len() {
        return None;
    }
    hay[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| i + from)
}

/// Match the whole of `text` against `pat`.
pub fn glob_match(pat: &str, text: &str) -> bool {
    glob_match_opts(pat, text, false)
}

/// As [`glob_match`], optionally ignoring case.
pub fn glob_match_opts(pat: &str, text: &str, icase: bool) -> bool {
    let p = pat.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    // Backtrack point: pattern index after the last `*` and the text index it resumes at.
    let mut star: Option<(usize, usize)> = None;
    loop {
        let mut ok = false;
        if pi < p.len() {
            match p[pi] {
                b'*' => {
                    pi += 1;
                    star = Some((pi, ti));
                    continue;
                }
                b'?' => {
                    if let Some((_, nt)) = next_char(t, ti) {
                        pi += 1;
                        ti = nt;
                        ok = true;
                    }
                }
                b'[' => {
                    if let Some((c, nt)) = next_char(t, ti) {
                        match match_class(p, pi, c, icase) {
                            Some((m, np)) => {
                                if m {
                                    pi = np;
                                    ti = nt;
                                    ok = true;
                                }
                            }
                            None => {
                                if c == '[' {
                                    pi += 1;
                                    ti = nt;
                                    ok = true;
                                }
                            }
                        }
                    }
                }
                b => {
                    let (pc, np) = if b == b'\\' && pi + 1 < p.len() {
                        next_char(p, pi + 1).unwrap_or(('\\', pi + 1))
                    } else {
                        next_char(p, pi).unwrap_or(('\0', pi + 1))
                    };
                    if let Some((c, nt)) = next_char(t, ti) {
                        if fold(c, icase) == fold(pc, icase) {
                            pi = np;
                            ti = nt;
                            ok = true;
                        }
                    }
                }
            }
        } else if ti >= t.len() {
            return true;
        }
        if ok {
            continue;
        }
        // Mismatch: let the last `*` swallow one more character.
        match star {
            Some((sp, st)) => match next_char(t, st) {
                Some((_, nt)) => {
                    star = Some((sp, nt));
                    pi = sp;
                    ti = nt;
                }
                None => return false,
            },
            None => return false,
        }
    }
}

/// Byte length of the shortest/longest prefix of `text` matching `pat`.
pub fn match_prefix(pat: &str, text: &str, longest: bool) -> Option<usize> {
    let mut ends: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    ends.push(text.len());
    if longest {
        ends.reverse();
    }
    ends.into_iter().find(|&e| glob_match(pat, &text[..e]))
}

/// Byte offset where the shortest/longest suffix of `text` matching `pat` starts.
pub fn match_suffix(pat: &str, text: &str, longest: bool) -> Option<usize> {
    let mut starts: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    starts.push(text.len());
    if !longest {
        starts.reverse();
    }
    starts.into_iter().find(|&s| glob_match(pat, &text[s..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches() {
        assert!(glob_match("*.rs", "main.rs"));
        assert!(!glob_match("*.rs", "main.rc"));
        assert!(glob_match("a?c", "abc"));
        assert!(glob_match("a?c", "aяc"));
        assert!(!glob_match("a?c", "ac"));
        assert!(glob_match("[a-c]x", "bx"));
        assert!(!glob_match("[!a-c]x", "bx"));
        assert!(glob_match("[^a-c]x", "dx"));
        assert!(glob_match("[]]", "]"));
        assert!(glob_match("[[:digit:]]*", "9a"));
        assert!(glob_match("a\\*b", "a*b"));
        assert!(!glob_match("a\\*b", "axb"));
        assert!(glob_match("*", ""));
        assert!(glob_match("**a*b*", "xxaxxbxx"));
        assert!(glob_match("[", "["));
        assert!(glob_match("a[b", "a[b"));
        assert!(glob_match_opts("*.TXT", "a.txt", true));
        assert!(!glob_match("abc", "abcd"));
        assert!(!glob_match("abcd", "abc"));
        assert!(glob_match("a*b*c", "aXbXbXc"));
    }

    #[test]
    fn helpers() {
        assert!(has_glob("a*"));
        assert!(!has_glob("a\\*"));
        assert_eq!(unescape("a\\*b"), "a*b");
        let mut s = String::new();
        escape_into(&mut s, "a*b[");
        assert_eq!(s, "a\\*b\\[");
        assert_eq!(match_prefix("*/", "a/b/c", false), Some(2));
        assert_eq!(match_prefix("*/", "a/b/c", true), Some(4));
        assert_eq!(match_suffix(".*", "a.b.c", false), Some(3));
        assert_eq!(match_suffix(".*", "a.b.c", true), Some(1));
        assert_eq!(match_suffix("x", "abc", true), None);
    }
}
