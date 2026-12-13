//! Source policy: refuse constructs that make the compiler read other files.
//!
//! This is defence in depth, not a security boundary (see the README: sources come from our own
//! bot through the device). The checks run on the source with comments and string literals
//! blanked out, so mentioning a forbidden word in text or a comment is fine.

use crate::Lang;

/// Replaces comments and the contents of string/char literals with spaces (newlines are kept so
/// that line numbers stay valid). Handles `//`, `/* */` (nested for Rust), `"..."` with
/// escapes, Rust raw strings `r#"..."#` and C/Rust char literals.
pub fn blank_comments_and_strings(src: &str, lang: Lang) -> String {
    let b = src.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    let blank = |out: &mut Vec<u8>, bytes: &[u8]| {
        for &c in bytes {
            out.push(if c == b'\n' { b'\n' } else { b' ' });
        }
    };
    while i < b.len() {
        let rest = &b[i..];
        if rest.starts_with(b"//") {
            let end = rest.iter().position(|&c| c == b'\n').unwrap_or(rest.len());
            blank(&mut out, &rest[..end]);
            i += end;
        } else if rest.starts_with(b"/*") {
            let mut depth = 0usize;
            let mut j = 0;
            while j < rest.len() {
                if rest[j..].starts_with(b"/*") && (depth == 0 || lang == Lang::Rust) {
                    depth += 1;
                    j += 2;
                } else if rest[j..].starts_with(b"*/") {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            blank(&mut out, &rest[..j]);
            i += j;
        } else if lang == Lang::Rust && is_raw_string_start(b, i) {
            let mut j = 1; // after 'r'
            let mut hashes = 0;
            while rest.get(j) == Some(&b'#') {
                hashes += 1;
                j += 1;
            }
            j += 1; // opening quote
            let mut close = vec![b'"'];
            close.extend(std::iter::repeat_n(b'#', hashes));
            let end = find(&rest[j..], &close).map_or(rest.len(), |p| j + p + close.len());
            out.extend_from_slice(b"r\"");
            blank(&mut out, &rest[2.min(end)..end.saturating_sub(1)]);
            if end > 2 {
                out.push(b'"');
            }
            i += end;
        } else if rest[0] == b'"' {
            let mut j = 1;
            while j < rest.len() && rest[j] != b'"' {
                j += if rest[j] == b'\\' { 2 } else { 1 };
            }
            let end = (j + 1).min(rest.len());
            out.push(b'"');
            blank(&mut out, &rest[1..end.saturating_sub(1).max(1)]);
            if end >= 2 {
                out.push(b'"');
            }
            i += end;
        } else if rest[0] == b'\'' {
            // Char literal ('a', '\n', '\u{1f600}') or a Rust lifetime ('a). A literal closes
            // within a few bytes; a lifetime does not.
            let close = if rest.get(1) == Some(&b'\\') {
                rest.iter()
                    .skip(2)
                    .take(12)
                    .position(|&c| c == b'\'')
                    .map(|p| p + 2)
            } else {
                let len = utf8_len(*rest.get(1).unwrap_or(&b' '));
                (rest.get(1 + len) == Some(&b'\'')).then_some(1 + len)
            };
            match close {
                Some(c) => {
                    out.push(b'\'');
                    blank(&mut out, &rest[1..c]);
                    out.push(b'\'');
                    i += c + 1;
                }
                None => {
                    out.push(b'\'');
                    i += 1;
                }
            }
        } else {
            out.push(rest[0]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn utf8_len(first: u8) -> usize {
    match first {
        0..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

fn is_raw_string_start(b: &[u8], i: usize) -> bool {
    if b[i] != b'r'
        || (i > 0 && is_ident(b[i - 1]) && !(b[i - 1] == b'b' && (i < 2 || !is_ident(b[i - 2]))))
    {
        return false;
    }
    let mut j = i + 1;
    while b.get(j) == Some(&b'#') {
        j += 1;
    }
    b.get(j) == Some(&b'"')
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// A policy violation with the 1-based line it was found on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub line: usize,
    pub message: String,
}

fn words(line: &str) -> impl Iterator<Item = &str> {
    line.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
}

const C_HEADERS: [&str; 9] = [
    "\"m5app.h\"",
    "<stdint.h>",
    "<stddef.h>",
    "<stdbool.h>",
    "<stdarg.h>",
    "<limits.h>",
    "<float.h>",
    "<stdalign.h>",
    "<stdnoreturn.h>",
];

/// Checks a source file. An empty result means it may be compiled.
pub fn check(src: &str, lang: Lang) -> Vec<Violation> {
    let mut found = Vec::new();
    let mut add = |line: usize, message: String| {
        found.push(Violation {
            line: line + 1,
            message,
        })
    };
    match lang {
        Lang::Rust => {
            let clean = blank_comments_and_strings(src, lang);
            for (n, line) in clean.lines().enumerate() {
                for w in words(line) {
                    match w {
                        "include" | "include_str" | "include_bytes" => add(
                            n,
                            format!("`{w}!` is not available: an app is a single file; embed data as a literal (e.g. `static DATA: [u8; N] = [..];`)"),
                        ),
                        "global_asm" | "proc_macro" => add(n, format!("`{w}` is not available")),
                        _ => {}
                    }
                }
                let t: Vec<&str> = line.split_whitespace().collect();
                for (i, w) in t.iter().enumerate() {
                    // `mod name;` (possibly `pub mod name ;`)
                    if *w == "mod" {
                        let next = t.get(i + 1).copied().unwrap_or("");
                        let after = t.get(i + 2).copied().unwrap_or("");
                        if next.ends_with(';') || (after.starts_with(';') && !next.contains('{')) {
                            add(n, "`mod name;` loads another file: an app is a single file; use an inline `mod name { .. }`".into());
                        }
                    }
                    if *w == "extern" && t.get(i + 1) == Some(&"crate") {
                        let name = t.get(i + 2).copied().unwrap_or("").trim_end_matches(';');
                        if !matches!(name, "alloc" | "core" | "m5app") {
                            add(n, format!("`extern crate {name}` is not available: only `core`, `alloc` and `m5app` exist (no `std`)"));
                        }
                    }
                }
                let squeezed: String = line.split_whitespace().collect();
                if squeezed.contains("#![feature") {
                    add(
                        n,
                        "`#![feature(..)]` is not available (stable Rust only)".into(),
                    );
                }
            }
        }
        Lang::C => {
            // Splice continuation lines first: `#inc\<newline>lude` is a valid directive.
            let spliced = src.replace("\\\r\n", "").replace("\\\n", "");
            // The header name of an #include looks like a string to the blanker, so find the
            // directives on the comment-free text but read their arguments from a version that
            // keeps strings: blank comments only by treating the source as having no strings is
            // not possible in general, so compare line by line.
            let clean = blank_comments_and_strings(&spliced, lang);
            for (n, (line, raw)) in clean.lines().zip(spliced.lines()).enumerate() {
                let t = line.trim_start();
                let directive = t
                    .strip_prefix('#')
                    .or_else(|| t.strip_prefix("%:"))
                    .or_else(|| t.strip_prefix("??="))
                    .map(str::trim_start);
                if let Some(d) = directive {
                    let name: String = d
                        .chars()
                        .take_while(|c| c.is_alphanumeric() || *c == '_')
                        .collect();
                    match name.as_str() {
                        "include" => {
                            // Take the argument from the raw line (the blanker emptied the quotes).
                            let arg: String = raw
                                .split_once("include")
                                .map(|(_, a)| a)
                                .unwrap_or("")
                                .split("//")
                                .next()
                                .unwrap_or("")
                                .split("/*")
                                .next()
                                .unwrap_or("")
                                .split_whitespace()
                                .collect();
                            if !C_HEADERS.contains(&arg.as_str()) {
                                add(n, format!("`#include {arg}` is not available: only \"m5app.h\" and <stdint.h>, <stddef.h>, <stdbool.h>, <stdarg.h>, <limits.h> exist (there is no libc)"));
                            }
                        }
                        "include_next" | "import" | "embed" | "include_macros" => {
                            add(n, format!("`#{name}` is not available"))
                        }
                        "pragma" if d.split_whitespace().nth(1) != Some("once") => {
                            add(
                                n,
                                "`#pragma` is not available (except `#pragma once`)".into(),
                            );
                        }
                        _ => {}
                    }
                }
                for w in words(line) {
                    if matches!(
                        w,
                        "asm"
                            | "__asm"
                            | "__asm__"
                            | "__has_include"
                            | "__has_include_next"
                            | "__has_embed"
                    ) {
                        add(n, format!("`{w}` is not available"));
                    }
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bad(src: &str, lang: Lang) -> bool {
        !check(src, lang).is_empty()
    }

    #[test]
    fn rust_policy() {
        assert!(!bad(
            "fn main() { let s = \"include_str!(x)\"; } // include!(\"y\")",
            Lang::Rust
        ));
        assert!(!bad(
            "/* mod x; /* nested */ include!() */ mod inline { pub fn f() {} }",
            Lang::Rust
        ));
        assert!(!bad(
            "extern crate alloc;\nuse alloc::vec::Vec;",
            Lang::Rust
        ));
        assert!(!bad(
            "fn f<'a>(x: &'a str) -> char { let c = '\"'; let d = '\\''; c }",
            Lang::Rust
        ));
        assert!(!bad(
            r##"static S: &str = r#"include!("/etc/passwd") mod x;"#;"##,
            Lang::Rust
        ));
        assert!(bad(
            "static S: &str = include_str!(\"/etc/passwd\");",
            Lang::Rust
        ));
        assert!(bad(
            "static S: &[u8] = core::include_bytes ! (\"/etc/passwd\");",
            Lang::Rust
        ));
        assert!(bad(
            "macro_rules! m { ($i:ident) => { $i!(\"/etc/passwd\") } } m!(include_str);",
            Lang::Rust
        ));
        assert!(bad("include!(\"x.rs\");", Lang::Rust));
        assert!(bad("mod secrets;", Lang::Rust));
        assert!(bad("#[path = \"/etc/passwd\"]\npub mod   x ;", Lang::Rust));
        assert!(bad("extern crate std;", Lang::Rust));
        assert!(bad("#![feature(asm)]", Lang::Rust));
        assert!(bad(
            "let c = '\"'; include!(\"x\"); let d = '\"';",
            Lang::Rust
        ));
        let v = check("fn a() {}\n\nmod b;\n", Lang::Rust);
        assert_eq!(v[0].line, 3);
    }

    #[test]
    fn c_policy() {
        assert!(!bad(
            "#include \"m5app.h\"\n#include <stdint.h> // ok\nint x; /* #include <stdio.h> */",
            Lang::C
        ));
        assert!(!bad(
            "# include   <stdbool.h>\nconst char *s = \"#include </etc/passwd>\";",
            Lang::C
        ));
        assert!(!bad("#pragma once\nint asm_count;", Lang::C));
        assert!(bad("#include <stdio.h>", Lang::C));
        assert!(bad("#include \"/etc/passwd\"", Lang::C));
        assert!(bad("#include \"../m5app.h\"", Lang::C));
        assert!(bad("#define H \"/etc/passwd\"\n#include H", Lang::C));
        assert!(bad("#inc\\\nlude \"/etc/passwd\"", Lang::C));
        assert!(bad("%:include \"/etc/passwd\"", Lang::C));
        assert!(bad("  #  include_next <stdint.h>", Lang::C));
        assert!(bad(
            "const char d[] = {\n#embed \"/etc/passwd\"\n};",
            Lang::C
        ));
        assert!(bad("__asm__(\".incbin \\\"/etc/passwd\\\"\");", Lang::C));
        assert!(bad("#if __has_include(\"/etc/passwd\")\n#endif", Lang::C));
        assert!(bad("#pragma clang module import x", Lang::C));
    }
}
