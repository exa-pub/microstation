//! Parser for the supported shell subset: a hand-written recursive-descent
//! parser with an on-demand lexer (shell lexing depends on the grammar
//! context). Unsupported constructs are reported precisely instead of being
//! misparsed.

use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use super::ast::*;

/// Maximum nesting of compound commands / substitutions.
pub const MAX_NEST: u32 = 24;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub msg: String,
    pub line: u32,
}

impl core::fmt::Display for ParseError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} (line {})", self.msg, self.line)
    }
}

type PResult<T> = Result<T, ParseError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Semi,
    DSemi,
    Amp,
    AndAnd,
    OrOr,
    Pipe,
    PipeAmp,
    LParen,
    RParen,
    Less,
    Great,
    DGreat,
    DLess,
    DLessDash,
    TLess,
    LessAnd,
    GreatAnd,
    AndGreat,
    AndDGreat,
    Clobber,
    LessGreat,
}

impl Op {
    fn text(self) -> &'static str {
        match self {
            Op::Semi => ";",
            Op::DSemi => ";;",
            Op::Amp => "&",
            Op::AndAnd => "&&",
            Op::OrOr => "||",
            Op::Pipe => "|",
            Op::PipeAmp => "|&",
            Op::LParen => "(",
            Op::RParen => ")",
            Op::Less => "<",
            Op::Great => ">",
            Op::DGreat => ">>",
            Op::DLess => "<<",
            Op::DLessDash => "<<-",
            Op::TLess => "<<<",
            Op::LessAnd => "<&",
            Op::GreatAnd => ">&",
            Op::AndGreat => "&>",
            Op::AndDGreat => "&>>",
            Op::Clobber => ">|",
            Op::LessGreat => "<>",
        }
    }

    fn is_redir(self) -> bool {
        matches!(
            self,
            Op::Less
                | Op::Great
                | Op::DGreat
                | Op::DLess
                | Op::DLessDash
                | Op::TLess
                | Op::LessAnd
                | Op::GreatAnd
                | Op::AndGreat
                | Op::AndDGreat
                | Op::Clobber
                | Op::LessGreat
        )
    }
}

#[derive(Debug, Clone)]
enum Tok {
    Word(Word),
    Op(Op),
    /// A file-descriptor number directly in front of a redirection operator.
    IoNum(u32),
    Newline,
    Eof,
}

/// How literal text ends and which characters are special while reading word parts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// An ordinary word: ends at blanks and operators.
    Word,
    /// Inside double quotes: ends at `"`.
    DQuote,
    /// The word of `${name:-word}`: ends at `}`. `dq` = inside double quotes.
    Brace { dq: bool },
    /// The pattern of `${name/pat/rep}`: ends at `/` or `}`.
    BraceSlash { dq: bool },
    /// A here-document body or arithmetic text: runs to the end of input.
    Text,
}

struct P<'a> {
    s: &'a [u8],
    pos: usize,
    line: u32,
    tok: Option<Tok>,
    /// Where the peeked token starts.
    tok_start: usize,
    /// `(position of the newline that ends the current line, where to resume)`
    /// once a here-document body after that newline has been consumed.
    heredoc: Option<(usize, usize)>,
    nest: u32,
}

const RESERVED_END: [&str; 9] = [
    "then", "else", "elif", "fi", "do", "done", "esac", "}", "in",
];

/// Parse a complete script.
pub fn parse(src: &str) -> PResult<Script> {
    parse_nested(src, 0)
}

fn parse_nested(src: &str, nest: u32) -> PResult<Script> {
    let mut p = P {
        s: src.as_bytes(),
        pos: 0,
        line: 1,
        tok: None,
        tok_start: 0,
        heredoc: None,
        nest,
    };
    let script = p.list()?;
    match p.peek()? {
        Tok::Eof => Ok(script),
        t => Err(p.unexpected(&t)),
    }
}

fn is_name_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Is `s` a valid variable name?
pub fn is_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && is_name_start(b[0]) && b.iter().all(|&c| is_name_char(c))
}

fn is_meta(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')'
    )
}

impl<'a> P<'a> {
    fn err<T>(&self, msg: impl Into<String>) -> PResult<T> {
        Err(ParseError {
            msg: msg.into(),
            line: self.line,
        })
    }

    fn unsupported<T>(&self, what: &str) -> PResult<T> {
        self.err(format!("not supported: {what}"))
    }

    fn unexpected(&self, t: &Tok) -> ParseError {
        let what = match t {
            Tok::Word(w) => match w.as_plain() {
                Some(s) => format!("'{s}'"),
                None => "word".to_string(),
            },
            Tok::Op(o) => format!("'{}'", o.text()),
            Tok::IoNum(n) => format!("'{n}'"),
            Tok::Newline => "newline".to_string(),
            Tok::Eof => "end of input".to_string(),
        };
        ParseError {
            msg: format!("syntax error: unexpected {what}"),
            line: self.line,
        }
    }

    fn enter(&mut self) -> PResult<()> {
        self.nest += 1;
        if self.nest > MAX_NEST {
            self.err("syntax error: commands nested too deeply")
        } else {
            Ok(())
        }
    }

    fn cur(&self) -> Option<u8> {
        self.s.get(self.pos).copied()
    }

    fn at(&self, off: usize) -> Option<u8> {
        self.s.get(self.pos + off).copied()
    }

    fn starts(&self, t: &str) -> bool {
        self.s[self.pos..].starts_with(t.as_bytes())
    }

    fn skip_blanks(&mut self) {
        loop {
            match self.cur() {
                Some(b' ') | Some(b'\t') | Some(b'\r') => self.pos += 1,
                Some(b'\\') if self.at(1) == Some(b'\n') => {
                    self.pos += 2;
                    self.line += 1;
                }
                _ => break,
            }
        }
    }

    // ---- lexer -------------------------------------------------------

    fn peek(&mut self) -> PResult<Tok> {
        if self.tok.is_none() {
            let t = self.lex()?;
            self.tok = Some(t);
        }
        Ok(self.tok.clone().unwrap_or(Tok::Eof))
    }

    fn next(&mut self) -> PResult<Tok> {
        let t = self.peek()?;
        self.tok = None;
        Ok(t)
    }

    fn lex(&mut self) -> PResult<Tok> {
        self.skip_blanks();
        self.tok_start = self.pos;
        let c = match self.cur() {
            Some(c) => c,
            None => return Ok(Tok::Eof),
        };
        if c == b'#' {
            while let Some(c) = self.cur() {
                if c == b'\n' {
                    break;
                }
                self.pos += 1;
            }
            return self.lex();
        }
        if c == b'\n' {
            self.line += 1;
            match self.heredoc.take() {
                Some((nl, resume)) if nl == self.pos => self.pos = resume,
                other => {
                    self.heredoc = other;
                    self.pos += 1;
                }
            }
            return Ok(Tok::Newline);
        }
        const OPS: [(&str, Op); 21] = [
            ("<<<", Op::TLess),
            ("<<-", Op::DLessDash),
            ("&>>", Op::AndDGreat),
            (";;", Op::DSemi),
            ("&&", Op::AndAnd),
            ("||", Op::OrOr),
            ("|&", Op::PipeAmp),
            ("<<", Op::DLess),
            (">>", Op::DGreat),
            ("<&", Op::LessAnd),
            (">&", Op::GreatAnd),
            ("&>", Op::AndGreat),
            (">|", Op::Clobber),
            ("<>", Op::LessGreat),
            (";", Op::Semi),
            ("&", Op::Amp),
            ("|", Op::Pipe),
            ("(", Op::LParen),
            (")", Op::RParen),
            ("<", Op::Less),
            (">", Op::Great),
        ];
        if self.starts(";&") || self.starts(";;&") {
            return self.unsupported("case fall-through (;& and ;;&)");
        }
        for (text, op) in OPS {
            if self.starts(text) {
                if (op == Op::Less || op == Op::Great) && self.at(1) == Some(b'(') {
                    return self.unsupported("process substitution <(...) / >(...)");
                }
                self.pos += text.len();
                return Ok(Tok::Op(op));
            }
        }
        // An IO number: digits directly followed by a redirection operator.
        if c.is_ascii_digit() {
            let mut i = self.pos;
            while i < self.s.len() && self.s[i].is_ascii_digit() {
                i += 1;
            }
            if i < self.s.len() && (self.s[i] == b'<' || self.s[i] == b'>') && i - self.pos <= 3 {
                let n: u32 = core::str::from_utf8(&self.s[self.pos..i])
                    .ok()
                    .and_then(|t| t.parse().ok())
                    .unwrap_or(0);
                self.pos = i;
                return Ok(Tok::IoNum(n));
            }
        }
        let parts = self.parts(Mode::Word)?;
        Ok(Tok::Word(Word { parts }))
    }

    // ---- words -------------------------------------------------------

    fn push_lit(parts: &mut Vec<WordPart>, c: char) {
        if let Some(WordPart::Lit(s)) = parts.last_mut() {
            s.push(c);
        } else {
            let mut s = String::new();
            s.push(c);
            parts.push(WordPart::Lit(s));
        }
    }

    fn push_quoted(parts: &mut Vec<WordPart>, text: &str, in_dq: bool) {
        if in_dq {
            // Inside double quotes plain `Lit` already means "quoted".
            if let Some(WordPart::Lit(s)) = parts.last_mut() {
                s.push_str(text);
            } else {
                parts.push(WordPart::Lit(text.to_string()));
            }
        } else if let Some(WordPart::Quoted(s)) = parts.last_mut() {
            s.push_str(text);
        } else {
            parts.push(WordPart::Quoted(text.to_string()));
        }
    }

    fn next_char(&mut self) -> Option<char> {
        let b = self.cur()?;
        if b < 0x80 {
            self.pos += 1;
            if b == b'\n' {
                self.line += 1;
            }
            return Some(b as char);
        }
        let len = if b >> 5 == 0b110 {
            2
        } else if b >> 4 == 0b1110 {
            3
        } else if b >> 3 == 0b11110 {
            4
        } else {
            1
        };
        let end = (self.pos + len).min(self.s.len());
        let c = core::str::from_utf8(&self.s[self.pos..end])
            .ok()
            .and_then(|t| t.chars().next())
            .unwrap_or(char::REPLACEMENT_CHARACTER);
        self.pos = if c == char::REPLACEMENT_CHARACTER {
            self.pos + 1
        } else {
            end
        };
        Some(c)
    }

    /// Read word parts until the terminator of `mode` (which is not consumed,
    /// except for the closing quote of `DQuote`... see callers).
    fn parts(&mut self, mode: Mode) -> PResult<Vec<WordPart>> {
        let mut parts: Vec<WordPart> = Vec::new();
        let dq = matches!(
            mode,
            Mode::DQuote | Mode::Text | Mode::Brace { dq: true } | Mode::BraceSlash { dq: true }
        );
        let start = self.pos;
        loop {
            let c = match self.cur() {
                Some(c) => c,
                None => match mode {
                    Mode::Word | Mode::Text => break,
                    Mode::DQuote => return self.err("syntax error: unterminated double quote"),
                    _ => return self.err("syntax error: unterminated ${...}"),
                },
            };
            match mode {
                Mode::Word if is_meta(c) => break,
                Mode::DQuote if c == b'"' => break,
                Mode::Brace { .. } if c == b'}' => break,
                Mode::BraceSlash { .. } if c == b'}' || c == b'/' => break,
                _ => {}
            }
            match c {
                b'\\' => {
                    self.pos += 1;
                    match self.cur() {
                        None => Self::push_quoted(&mut parts, "\\", dq),
                        Some(b'\n') => {
                            self.pos += 1;
                            self.line += 1;
                        }
                        Some(n) => {
                            if dq {
                                let special = match mode {
                                    Mode::Text => matches!(n, b'$' | b'`' | b'\\'),
                                    Mode::Brace { .. } | Mode::BraceSlash { .. } => {
                                        matches!(n, b'$' | b'`' | b'\\' | b'"' | b'}' | b'/')
                                    }
                                    _ => matches!(n, b'$' | b'`' | b'\\' | b'"'),
                                };
                                if !special {
                                    Self::push_quoted(&mut parts, "\\", true);
                                }
                            }
                            if let Some(ch) = self.next_char() {
                                let mut buf = [0u8; 4];
                                Self::push_quoted(&mut parts, ch.encode_utf8(&mut buf), dq);
                            }
                        }
                    }
                }
                b'\'' if !dq => {
                    self.pos += 1;
                    let begin = self.pos;
                    loop {
                        match self.cur() {
                            None => return self.err("syntax error: unterminated single quote"),
                            Some(b'\'') => break,
                            Some(b'\n') => {
                                self.line += 1;
                                self.pos += 1;
                            }
                            Some(_) => self.pos += 1,
                        }
                    }
                    let text = String::from_utf8_lossy(&self.s[begin..self.pos]).into_owned();
                    self.pos += 1;
                    // Always emit a part so that '' yields an empty field.
                    if let Some(WordPart::Quoted(s)) = parts.last_mut() {
                        s.push_str(&text);
                    } else {
                        parts.push(WordPart::Quoted(text));
                    }
                }
                b'"' if !dq => {
                    self.pos += 1;
                    self.enter()?;
                    let inner = self.parts(Mode::DQuote)?;
                    self.nest -= 1;
                    self.pos += 1; // closing quote
                    parts.push(WordPart::DQuoted(inner));
                }
                b'"' if matches!(
                    mode,
                    Mode::Brace { dq: true } | Mode::BraceSlash { dq: true }
                ) =>
                {
                    // Quotes inside "${x:-"..."}" just group; drop them.
                    self.pos += 1;
                }
                b'$' => {
                    self.pos += 1;
                    self.dollar(&mut parts, dq)?;
                }
                b'`' => {
                    self.pos += 1;
                    let mut raw = String::new();
                    loop {
                        match self.next_char() {
                            None => return self.err("syntax error: unterminated backquote"),
                            Some('`') => break,
                            Some('\\') => match self.cur() {
                                Some(b'`') | Some(b'\\') | Some(b'$') => {
                                    if let Some(ch) = self.next_char() {
                                        raw.push(ch);
                                    }
                                }
                                _ => raw.push('\\'),
                            },
                            Some(ch) => raw.push(ch),
                        }
                    }
                    self.enter()?;
                    let script = parse_nested(&raw, self.nest).map_err(|mut e| {
                        e.line += self.line - 1;
                        e
                    })?;
                    self.nest -= 1;
                    parts.push(WordPart::Cmd(Rc::new(script)));
                }
                b'~' if mode == Mode::Word
                    && self.pos == start
                    && self.at(1).is_none_or(|n| n == b'/' || is_meta(n)) =>
                {
                    self.pos += 1;
                    parts.push(WordPart::Tilde);
                }
                _ => {
                    if let Some(ch) = self.next_char() {
                        Self::push_lit(&mut parts, ch);
                    }
                }
            }
        }
        Ok(parts)
    }

    /// Parse what follows a `$` (already consumed).
    fn dollar(&mut self, parts: &mut Vec<WordPart>, dq: bool) -> PResult<()> {
        let c = match self.cur() {
            Some(c) => c,
            None => {
                Self::push_quoted(parts, "$", dq);
                return Ok(());
            }
        };
        match c {
            b'(' => {
                if self.at(1) == Some(b'(') {
                    if let Some(end) = self.find_arith_end(self.pos + 2) {
                        let text = String::from_utf8_lossy(&self.s[self.pos + 2..end]).into_owned();
                        self.pos = end + 2;
                        self.enter()?;
                        let inner = parse_text(&text, self.nest, self.line)?;
                        self.nest -= 1;
                        parts.push(WordPart::Arith(inner));
                        return Ok(());
                    }
                }
                self.pos += 1;
                self.enter()?;
                let saved_tok = self.tok.take();
                let script = self.list()?;
                match self.next()? {
                    Tok::Op(Op::RParen) => {}
                    Tok::Eof => return self.err("syntax error: unterminated $(...)"),
                    t => return Err(self.unexpected(&t)),
                }
                self.tok = saved_tok;
                self.nest -= 1;
                parts.push(WordPart::Cmd(Rc::new(script)));
            }
            b'{' => {
                self.pos += 1;
                let p = self.braced_param(dq)?;
                parts.push(WordPart::Param(p));
            }
            b'\'' if !dq => {
                self.pos += 1;
                let text = self.ansi_c_string()?;
                parts.push(WordPart::Quoted(text));
            }
            b'"' if !dq => {
                // $"..." (locale translation): an ordinary double-quoted string.
            }
            c if is_name_start(c) => {
                let begin = self.pos;
                while self.cur().is_some_and(is_name_char) {
                    self.pos += 1;
                }
                let name = String::from_utf8_lossy(&self.s[begin..self.pos]).into_owned();
                parts.push(WordPart::Param(Param {
                    name,
                    op: ParamOp::Plain,
                }));
            }
            b'0'..=b'9' | b'?' | b'#' | b'@' | b'*' | b'$' | b'!' | b'-' => {
                self.pos += 1;
                parts.push(WordPart::Param(Param {
                    name: (c as char).to_string(),
                    op: ParamOp::Plain,
                }));
            }
            _ => Self::push_quoted(parts, "$", dq),
        }
        Ok(())
    }

    /// Find the `))` that closes an arithmetic expansion starting at `from`.
    fn find_arith_end(&self, from: usize) -> Option<usize> {
        let mut depth = 0i32;
        let mut i = from;
        while i < self.s.len() {
            match self.s[i] {
                b'(' => depth += 1,
                b')' => {
                    if depth == 0 {
                        return if self.s.get(i + 1) == Some(&b')') {
                            Some(i)
                        } else {
                            None
                        };
                    }
                    depth -= 1;
                }
                b'\n' | b';' if depth == 0 => {
                    // `$((cmd; cmd) | cmd)` is a command substitution.
                    return None;
                }
                _ => {}
            }
            i += 1;
        }
        None
    }

    fn ansi_c_string(&mut self) -> PResult<String> {
        let mut out = String::new();
        loop {
            match self.next_char() {
                None => return self.err("syntax error: unterminated $'...'"),
                Some('\'') => return Ok(out),
                Some('\\') => match self.next_char() {
                    None => return self.err("syntax error: unterminated $'...'"),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('a') => out.push('\x07'),
                    Some('b') => out.push('\x08'),
                    Some('e') | Some('E') => out.push('\x1b'),
                    Some('f') => out.push('\x0c'),
                    Some('v') => out.push('\x0b'),
                    Some(d @ '0'..='7') => {
                        let mut v = d as u32 - '0' as u32;
                        let mut n = 1;
                        while n < 3 && self.cur().is_some_and(|c| (b'0'..=b'7').contains(&c)) {
                            v = v * 8 + (self.cur().unwrap_or(b'0') - b'0') as u32;
                            self.pos += 1;
                            n += 1;
                        }
                        out.push(char::from_u32(v).unwrap_or('\0'));
                    }
                    Some('x') => {
                        let mut v = 0u32;
                        let mut n = 0;
                        while n < 2 && self.cur().is_some_and(|c| c.is_ascii_hexdigit()) {
                            v = v * 16
                                + (self.cur().unwrap_or(b'0') as char)
                                    .to_digit(16)
                                    .unwrap_or(0);
                            self.pos += 1;
                            n += 1;
                        }
                        out.push(char::from_u32(v).unwrap_or('\0'));
                    }
                    Some('u') => {
                        let mut v = 0u32;
                        let mut n = 0;
                        while n < 4 && self.cur().is_some_and(|c| c.is_ascii_hexdigit()) {
                            v = v * 16
                                + (self.cur().unwrap_or(b'0') as char)
                                    .to_digit(16)
                                    .unwrap_or(0);
                            self.pos += 1;
                            n += 1;
                        }
                        out.push(char::from_u32(v).unwrap_or(char::REPLACEMENT_CHARACTER));
                    }
                    Some(c) => {
                        if !matches!(c, '\\' | '\'' | '"' | '?') {
                            out.push('\\');
                        }
                        out.push(c);
                    }
                },
                Some(c) => out.push(c),
            }
        }
    }

    fn brace_word(&mut self, dq: bool) -> PResult<Word> {
        let parts = self.parts(Mode::Brace { dq })?;
        Ok(Word { parts })
    }

    /// Parse `${...}` after the opening brace.
    fn braced_param(&mut self, dq: bool) -> PResult<Param> {
        self.enter()?;
        let r = self.braced_param_inner(dq);
        self.nest -= 1;
        r
    }

    fn braced_param_inner(&mut self, dq: bool) -> PResult<Param> {
        let mut length = false;
        if self.cur() == Some(b'#') && self.at(1).is_some_and(|c| c != b'}') {
            length = true;
            self.pos += 1;
        }
        if self.cur() == Some(b'!') && self.at(1).is_some_and(|c| c != b'}') {
            return self.unsupported("indirect expansion ${!name}");
        }
        let begin = self.pos;
        match self.cur() {
            Some(c) if is_name_start(c) => {
                while self.cur().is_some_and(is_name_char) {
                    self.pos += 1;
                }
            }
            Some(c) if c.is_ascii_digit() => {
                while self.cur().is_some_and(|c| c.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            Some(b'?') | Some(b'#') | Some(b'@') | Some(b'*') | Some(b'$') | Some(b'!')
            | Some(b'-') => self.pos += 1,
            _ => return self.err("syntax error: bad substitution"),
        }
        let name = String::from_utf8_lossy(&self.s[begin..self.pos]).into_owned();
        if self.cur() == Some(b'[') {
            return self.unsupported("arrays (${name[...]})");
        }
        if length {
            if self.cur() != Some(b'}') {
                return self.err("syntax error: bad substitution");
            }
            self.pos += 1;
            return Ok(Param {
                name,
                op: ParamOp::Length,
            });
        }
        let c = match self.cur() {
            Some(c) => c,
            None => return self.err("syntax error: unterminated ${...}"),
        };
        let op = match c {
            b'}' => ParamOp::Plain,
            b':' | b'-' | b'=' | b'+' | b'?' => {
                let colon = c == b':';
                let opc = if colon { self.at(1) } else { Some(c) };
                match opc {
                    Some(o @ (b'-' | b'=' | b'+' | b'?')) => {
                        self.pos += if colon { 2 } else { 1 };
                        let word = self.brace_word(dq)?;
                        match o {
                            b'-' => ParamOp::Default { colon, word },
                            b'=' => ParamOp::Assign { colon, word },
                            b'+' => ParamOp::Alt { colon, word },
                            _ => ParamOp::Error { colon, word },
                        }
                    }
                    _ => {
                        // ${name:offset[:length]}
                        self.pos += 1;
                        let begin = self.pos;
                        let mut depth = 0;
                        let mut split = None;
                        loop {
                            match self.cur() {
                                None => return self.err("syntax error: unterminated ${...}"),
                                Some(b'}') if depth == 0 => break,
                                Some(b'(') => depth += 1,
                                Some(b')') => depth -= 1,
                                Some(b':') if depth == 0 && split.is_none() => {
                                    split = Some(self.pos)
                                }
                                _ => {}
                            }
                            self.pos += 1;
                        }
                        let text = |a: usize, b: usize| {
                            String::from_utf8_lossy(&self.s[a..b]).into_owned()
                        };
                        match split {
                            Some(m) => ParamOp::Substr {
                                offset: text(begin, m),
                                length: Some(text(m + 1, self.pos)),
                            },
                            None => ParamOp::Substr {
                                offset: text(begin, self.pos),
                                length: None,
                            },
                        }
                    }
                }
            }
            b'#' | b'%' => {
                let longest = self.at(1) == Some(c);
                self.pos += if longest { 2 } else { 1 };
                let pat = self.brace_word(dq)?;
                if c == b'#' {
                    ParamOp::TrimPrefix { longest, pat }
                } else {
                    ParamOp::TrimSuffix { longest, pat }
                }
            }
            b'/' => {
                let all = self.at(1) == Some(b'/');
                self.pos += if all { 2 } else { 1 };
                let pat = Word {
                    parts: self.parts(Mode::BraceSlash { dq })?,
                };
                let rep = if self.cur() == Some(b'/') {
                    self.pos += 1;
                    self.brace_word(dq)?
                } else {
                    Word::default()
                };
                ParamOp::Replace { all, pat, rep }
            }
            b'^' | b',' => {
                let all = self.at(1) == Some(c);
                self.pos += if all { 2 } else { 1 };
                ParamOp::Case {
                    upper: c == b'^',
                    all,
                }
            }
            b'@' => return self.unsupported("${name@operator}"),
            _ => return self.err("syntax error: bad substitution"),
        };
        if self.cur() != Some(b'}') {
            return self.err("syntax error: bad substitution");
        }
        self.pos += 1;
        Ok(Param { name, op })
    }

    // ---- here-documents ------------------------------------------------

    /// Position of the newline that ends the current line, looking from
    /// `self.pos` and skipping quoted text.
    fn line_end(&self) -> Option<usize> {
        let mut i = self.pos;
        let mut quote: Option<u8> = None;
        while i < self.s.len() {
            let c = self.s[i];
            match quote {
                Some(q) => {
                    if c == b'\\' && q == b'"' {
                        i += 1;
                    } else if c == q {
                        quote = None;
                    }
                }
                None => match c {
                    b'\\' => i += 1,
                    b'\'' | b'"' => quote = Some(c),
                    b'\n' => return Some(i),
                    _ => {}
                },
            }
            i += 1;
        }
        None
    }

    /// Read the body of a here-document whose operator was just parsed.
    fn heredoc_body(&mut self, delim: &str, strip_tabs: bool) -> String {
        let (nl, mut i) = match self.heredoc {
            Some((nl, resume)) => (nl, resume),
            None => match self.line_end() {
                Some(nl) => (nl, nl + 1),
                None => return String::new(),
            },
        };
        let mut body = String::new();
        loop {
            if i >= self.s.len() {
                break;
            }
            let end = self.s[i..]
                .iter()
                .position(|&c| c == b'\n')
                .map_or(self.s.len(), |k| i + k);
            let mut line = &self.s[i..end];
            if strip_tabs {
                while line.first() == Some(&b'\t') {
                    line = &line[1..];
                }
            }
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            i = (end + 1).min(self.s.len());
            self.line += 1;
            if line == delim.as_bytes() {
                break;
            }
            body.push_str(&String::from_utf8_lossy(line));
            body.push('\n');
            if end >= self.s.len() {
                i = self.s.len();
                break;
            }
        }
        self.heredoc = Some((nl, i));
        body
    }

    // ---- grammar ---------------------------------------------------------

    fn skip_newlines(&mut self) -> PResult<()> {
        while matches!(self.peek()?, Tok::Newline) {
            self.next()?;
        }
        Ok(())
    }

    fn peek_plain(&mut self) -> PResult<Option<String>> {
        Ok(match self.peek()? {
            Tok::Word(w) => w.as_plain().map(|s| s.to_string()),
            _ => None,
        })
    }

    fn expect_word(&mut self, kw: &str) -> PResult<()> {
        match self.next()? {
            Tok::Word(w) if w.as_plain() == Some(kw) => Ok(()),
            t => {
                let e = self.unexpected(&t);
                Err(ParseError {
                    msg: format!("{} (expected '{kw}')", e.msg),
                    line: e.line,
                })
            }
        }
    }

    /// A list of commands up to a terminator (`)`, `}`, `fi`, ... or EOF).
    fn list(&mut self) -> PResult<Script> {
        let mut items = Vec::new();
        loop {
            loop {
                match self.peek()? {
                    Tok::Newline => {
                        self.next()?;
                    }
                    Tok::Op(Op::Semi) if items.is_empty() => {
                        return self.err("syntax error: unexpected ';'");
                    }
                    _ => break,
                }
            }
            match self.peek()? {
                Tok::Eof | Tok::Op(Op::RParen) | Tok::Op(Op::DSemi) => break,
                Tok::Word(w) if w.as_plain().is_some_and(|s| RESERVED_END.contains(&s)) => break,
                _ => {}
            }
            let start = self.tok_start;
            let list = self.and_or()?;
            let mut background = false;
            let mut text = String::new();
            match self.peek()? {
                Tok::Op(Op::Amp) => {
                    let end = self.tok_start.min(self.s.len());
                    text = String::from_utf8_lossy(&self.s[start.min(end)..end])
                        .trim()
                        .to_string();
                    self.next()?;
                    background = true;
                }
                Tok::Op(Op::Semi) | Tok::Newline => {
                    self.next()?;
                }
                _ => {}
            }
            items.push(Item {
                list: Rc::new(list),
                background,
                text,
            });
        }
        Ok(Script { items })
    }

    fn and_or(&mut self) -> PResult<AndOr> {
        let first = self.pipeline()?;
        let mut rest = Vec::new();
        loop {
            let is_and = match self.peek()? {
                Tok::Op(Op::AndAnd) => true,
                Tok::Op(Op::OrOr) => false,
                _ => break,
            };
            self.next()?;
            self.skip_newlines()?;
            rest.push((is_and, self.pipeline()?));
        }
        Ok(AndOr { first, rest })
    }

    fn pipeline(&mut self) -> PResult<Pipeline> {
        let mut negate = false;
        while self.peek_plain()?.as_deref() == Some("!") {
            self.next()?;
            negate = !negate;
        }
        let mut cmds = alloc::vec![self.command()?];
        loop {
            match self.peek()? {
                Tok::Op(Op::Pipe) => {
                    self.next()?;
                }
                Tok::Op(Op::PipeAmp) => {
                    self.next()?;
                    // `a |& b` is `a 2>&1 | b`.
                    if let Some(last) = cmds.last_mut() {
                        last.redirs.push(Redir {
                            fd: Some(2),
                            kind: RedirKind::DupOut,
                            target: Word::lit("1"),
                        });
                    }
                }
                _ => break,
            }
            self.skip_newlines()?;
            cmds.push(self.command()?);
        }
        Ok(Pipeline { negate, cmds })
    }

    fn command(&mut self) -> PResult<Command> {
        self.enter()?;
        let r = self.command_inner();
        self.nest -= 1;
        r
    }

    fn command_inner(&mut self) -> PResult<Command> {
        // `(( expr ))` must be recognised before `(` is lexed as a subshell.
        if self.tok.is_none() {
            self.skip_blanks();
            if self.starts("((") {
                if let Some(end) = self.find_arith_end(self.pos + 2) {
                    let text = String::from_utf8_lossy(&self.s[self.pos + 2..end]).into_owned();
                    self.pos = end + 2;
                    let redirs = self.redirs()?;
                    return Ok(Command {
                        kind: CmdKind::Arith(text),
                        redirs,
                    });
                }
            }
        }
        // The `(` may already have been lexed as a token of its own.
        if matches!(self.tok, Some(Tok::Op(Op::LParen)))
            && self.s[self.tok_start..].starts_with(b"((")
        {
            if let Some(end) = self.find_arith_end(self.tok_start + 2) {
                let text = String::from_utf8_lossy(&self.s[self.tok_start + 2..end]).into_owned();
                self.pos = end + 2;
                self.tok = None;
                let redirs = self.redirs()?;
                return Ok(Command {
                    kind: CmdKind::Arith(text),
                    redirs,
                });
            }
        }
        let kind = match self.peek()? {
            Tok::Op(Op::LParen) => {
                self.next()?;
                let body = self.list()?;
                match self.next()? {
                    Tok::Op(Op::RParen) => {}
                    t => return Err(self.unexpected(&t)),
                }
                CmdKind::Subshell(body)
            }
            Tok::Word(w) => match w.as_plain() {
                Some("{") => {
                    self.next()?;
                    let body = self.list()?;
                    self.expect_word("}")?;
                    CmdKind::Group(body)
                }
                Some("if") => {
                    self.next()?;
                    self.if_command()?
                }
                Some(kw @ ("while" | "until")) => {
                    let until = kw == "until";
                    self.next()?;
                    let cond = self.list()?;
                    self.expect_word("do")?;
                    let body = self.list()?;
                    self.expect_word("done")?;
                    CmdKind::While { until, cond, body }
                }
                Some("for") => {
                    self.next()?;
                    self.for_command()?
                }
                Some("case") => {
                    self.next()?;
                    self.case_command()?
                }
                Some("[[") => {
                    self.next()?;
                    self.cond_command()?
                }
                Some("function") => {
                    self.next()?;
                    let name = match self.next()? {
                        Tok::Word(w) => match w.as_plain() {
                            Some(n) => n.to_string(),
                            None => return self.err("syntax error: bad function name"),
                        },
                        t => return Err(self.unexpected(&t)),
                    };
                    if matches!(self.peek()?, Tok::Op(Op::LParen)) {
                        self.next()?;
                        match self.next()? {
                            Tok::Op(Op::RParen) => {}
                            t => return Err(self.unexpected(&t)),
                        }
                    }
                    self.skip_newlines()?;
                    let body = self.command()?;
                    return Ok(Command {
                        kind: CmdKind::FuncDef {
                            name,
                            body: Rc::new(body),
                        },
                        redirs: Vec::new(),
                    });
                }
                Some("select") => return self.unsupported("select loops"),
                Some("coproc") => return self.unsupported("coprocesses"),
                Some(kw) if RESERVED_END.contains(&kw) => {
                    let t = self.peek()?;
                    return Err(self.unexpected(&t));
                }
                _ => return self.simple_command(),
            },
            Tok::IoNum(_) => return self.simple_command(),
            Tok::Op(o) if o.is_redir() => return self.simple_command(),
            t => return Err(self.unexpected(&t)),
        };
        let redirs = self.redirs()?;
        Ok(Command { kind, redirs })
    }

    fn if_command(&mut self) -> PResult<CmdKind> {
        let mut arms = Vec::new();
        let mut otherwise = None;
        loop {
            let cond = self.list()?;
            self.expect_word("then")?;
            let body = self.list()?;
            arms.push((cond, body));
            match self.peek_plain()?.as_deref() {
                Some("elif") => {
                    self.next()?;
                }
                Some("else") => {
                    self.next()?;
                    otherwise = Some(self.list()?);
                    self.expect_word("fi")?;
                    break;
                }
                _ => {
                    self.expect_word("fi")?;
                    break;
                }
            }
        }
        Ok(CmdKind::If { arms, otherwise })
    }

    fn for_command(&mut self) -> PResult<CmdKind> {
        let at = if self.tok.is_none() {
            self.skip_blanks();
            self.pos
        } else {
            self.tok_start
        };
        if self.s[at.min(self.s.len())..].starts_with(b"((") {
            return self
                .unsupported("C-style for ((...)); use: for i in $(seq 1 10) or a while loop");
        }
        let var = match self.next()? {
            Tok::Word(w) => match w.as_plain() {
                Some(n) if is_name(n) => n.to_string(),
                _ => return self.err("syntax error: bad for loop variable"),
            },
            t => return Err(self.unexpected(&t)),
        };
        let mut items = None;
        self.skip_newlines_before_in()?;
        if self.peek_plain()?.as_deref() == Some("in") {
            self.next()?;
            let mut words = Vec::new();
            loop {
                match self.peek()? {
                    Tok::Word(w) => {
                        self.next()?;
                        words.push(w);
                    }
                    Tok::Op(Op::Semi) | Tok::Newline => {
                        self.next()?;
                        break;
                    }
                    t => return Err(self.unexpected(&t)),
                }
            }
            items = Some(words);
        } else if matches!(self.peek()?, Tok::Op(Op::Semi)) {
            self.next()?;
        }
        self.skip_newlines()?;
        self.expect_word("do")?;
        let body = self.list()?;
        self.expect_word("done")?;
        Ok(CmdKind::For { var, items, body })
    }

    fn skip_newlines_before_in(&mut self) -> PResult<()> {
        self.skip_newlines()
    }

    fn case_command(&mut self) -> PResult<CmdKind> {
        let word = match self.next()? {
            Tok::Word(w) => w,
            t => return Err(self.unexpected(&t)),
        };
        self.skip_newlines()?;
        self.expect_word("in")?;
        let mut arms = Vec::new();
        loop {
            self.skip_newlines()?;
            if self.peek_plain()?.as_deref() == Some("esac") {
                self.next()?;
                break;
            }
            if matches!(self.peek()?, Tok::Op(Op::LParen)) {
                self.next()?;
            }
            let mut pats = Vec::new();
            loop {
                match self.next()? {
                    Tok::Word(w) => pats.push(w),
                    t => return Err(self.unexpected(&t)),
                }
                match self.next()? {
                    Tok::Op(Op::Pipe) => {}
                    Tok::Op(Op::RParen) => break,
                    t => return Err(self.unexpected(&t)),
                }
            }
            let body = self.list()?;
            arms.push((pats, body));
            match self.peek()? {
                Tok::Op(Op::DSemi) => {
                    self.next()?;
                }
                _ => {
                    self.skip_newlines()?;
                    self.expect_word("esac")?;
                    break;
                }
            }
        }
        Ok(CmdKind::Case { word, arms })
    }

    fn cond_command(&mut self) -> PResult<CmdKind> {
        let mut words = Vec::new();
        loop {
            match self.next()? {
                Tok::Word(w) => {
                    if w.as_plain() == Some("]]") {
                        break;
                    }
                    words.push(w);
                }
                Tok::Op(
                    o @ (Op::AndAnd
                    | Op::OrOr
                    | Op::LParen
                    | Op::RParen
                    | Op::Less
                    | Op::Great
                    | Op::Pipe),
                ) => words.push(Word::lit(o.text())),
                Tok::Newline => {}
                Tok::Eof => return self.err("syntax error: missing ']]'"),
                t => return Err(self.unexpected(&t)),
            }
        }
        Ok(CmdKind::Cond(words))
    }

    fn redirs(&mut self) -> PResult<Vec<Redir>> {
        let mut out = Vec::new();
        loop {
            match self.peek()? {
                Tok::IoNum(_) => {}
                Tok::Op(o) if o.is_redir() => {}
                _ => break,
            }
            out.push(self.redir()?);
        }
        Ok(out)
    }

    fn redir(&mut self) -> PResult<Redir> {
        let mut fd = None;
        if let Tok::IoNum(n) = self.peek()? {
            self.next()?;
            fd = Some(n);
        }
        let op = match self.next()? {
            Tok::Op(o) if o.is_redir() => o,
            t => return Err(self.unexpected(&t)),
        };
        let target = match self.next()? {
            Tok::Word(w) => w,
            t => return Err(self.unexpected(&t)),
        };
        let kind = match op {
            Op::Less => RedirKind::In,
            Op::Great | Op::Clobber => RedirKind::Out,
            Op::DGreat => RedirKind::Append,
            Op::LessAnd => RedirKind::DupIn,
            Op::GreatAnd => {
                // `>&file` (no fd, not a number) is `&>file`.
                let numeric = target
                    .as_plain()
                    .is_some_and(|s| s == "-" || s.bytes().all(|b| b.is_ascii_digit()));
                if numeric || fd.is_some() || !matches!(target.parts.as_slice(), [WordPart::Lit(_)])
                {
                    RedirKind::DupOut
                } else {
                    RedirKind::OutErr
                }
            }
            Op::AndGreat => RedirKind::OutErr,
            Op::AndDGreat => RedirKind::AppendOutErr,
            Op::TLess => RedirKind::HereString,
            Op::LessGreat => return self.unsupported("read-write redirection <>"),
            Op::DLess | Op::DLessDash => {
                let mut quoted = false;
                let mut delim = String::new();
                for p in &target.parts {
                    match p {
                        WordPart::Lit(s) => delim.push_str(s),
                        WordPart::Quoted(s) => {
                            quoted = true;
                            delim.push_str(s);
                        }
                        WordPart::DQuoted(inner) => {
                            quoted = true;
                            for q in inner {
                                if let WordPart::Lit(s) = q {
                                    delim.push_str(s);
                                }
                            }
                        }
                        _ => return self.err("syntax error: bad here-document delimiter"),
                    }
                }
                let body = self.heredoc_body(&delim, op == Op::DLessDash);
                let parts = if quoted {
                    alloc::vec![WordPart::Quoted(body)]
                } else {
                    self.enter()?;
                    let p = parse_text(&body, self.nest, self.line)?;
                    self.nest -= 1;
                    alloc::vec![WordPart::DQuoted(p)]
                };
                return Ok(Redir {
                    fd,
                    kind: RedirKind::HereDoc,
                    target: Word { parts },
                });
            }
            _ => return self.err("syntax error: bad redirection"),
        };
        Ok(Redir { fd, kind, target })
    }

    fn simple_command(&mut self) -> PResult<Command> {
        let mut assigns = Vec::new();
        let mut words: Vec<Word> = Vec::new();
        let mut redirs = Vec::new();
        loop {
            match self.peek()? {
                Tok::IoNum(_) => redirs.push(self.redir()?),
                Tok::Op(o) if o.is_redir() => redirs.push(self.redir()?),
                Tok::Op(Op::LParen) => {
                    // `name()`: a function definition.
                    if words.len() == 1 && assigns.is_empty() && redirs.is_empty() {
                        if let Some(name) = words[0].as_plain().map(|s| s.to_string()) {
                            self.next()?;
                            match self.next()? {
                                Tok::Op(Op::RParen) => {}
                                t => return Err(self.unexpected(&t)),
                            }
                            self.skip_newlines()?;
                            let body = self.command()?;
                            return Ok(Command {
                                kind: CmdKind::FuncDef {
                                    name,
                                    body: Rc::new(body),
                                },
                                redirs: Vec::new(),
                            });
                        }
                    }
                    let t = self.peek()?;
                    return Err(self.unexpected(&t));
                }
                Tok::Word(w) => {
                    self.next()?;
                    if words.is_empty() {
                        if let Some(a) = split_assignment(&w) {
                            if a.value.parts.is_empty()
                                && self.tok.is_none()
                                && self.cur() == Some(b'(')
                            {
                                return self.unsupported(
                                    "arrays (name=(...)); use separate variables or a file",
                                );
                            }
                            assigns.push(a);
                            continue;
                        }
                    }
                    words.push(w);
                }
                _ => break,
            }
        }
        if words.is_empty() && assigns.is_empty() && redirs.is_empty() {
            let t = self.peek()?;
            return Err(self.unexpected(&t));
        }
        Ok(Command {
            kind: CmdKind::Simple { assigns, words },
            redirs,
        })
    }
}

/// Split `NAME=value` / `NAME+=value` words.
fn split_assignment(w: &Word) -> Option<Assign> {
    let first = match w.parts.first() {
        Some(WordPart::Lit(s)) => s,
        _ => return None,
    };
    let eq = first.find('=')?;
    let (mut name, append) = (&first[..eq], false);
    let append = if let Some(n) = name.strip_suffix('+') {
        name = n;
        true
    } else {
        append
    };
    if !is_name(name) {
        return None;
    }
    let mut parts = Vec::new();
    let rest = &first[eq + 1..];
    if !rest.is_empty() {
        // A `~` right after `=` expands like at the start of a word.
        if rest == "~" && w.parts.len() == 1 {
            parts.push(WordPart::Tilde);
        } else if let Some(r) = rest.strip_prefix("~/") {
            parts.push(WordPart::Tilde);
            parts.push(WordPart::Lit(format!("/{r}")));
        } else {
            parts.push(WordPart::Lit(rest.to_string()));
        }
    }
    parts.extend(w.parts[1..].iter().cloned());
    Some(Assign {
        name: name.to_string(),
        value: Word { parts },
        append,
    })
}

/// Parse text in which only `$`, backquote and backslash are special
/// (here-document bodies, arithmetic expressions).
fn parse_text(text: &str, nest: u32, line: u32) -> PResult<Vec<WordPart>> {
    let mut p = P {
        s: text.as_bytes(),
        pos: 0,
        line,
        tok: None,
        tok_start: 0,
        heredoc: None,
        nest,
    };
    p.parts(Mode::Text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(src: &str) -> Script {
        match parse(src) {
            Ok(s) => s,
            Err(e) => panic!("parse error for {src:?}: {e}"),
        }
    }

    fn simple(s: &Script, i: usize) -> (&Vec<Assign>, &Vec<Word>, &Vec<Redir>) {
        let c = &s.items[i].list.first.cmds[0];
        match &c.kind {
            CmdKind::Simple { assigns, words } => (assigns, words, &c.redirs),
            k => panic!("not simple: {k:?}"),
        }
    }

    #[test]
    fn simple_commands() {
        let s = ok("echo hello world");
        assert_eq!(simple(&s, 0).1.len(), 3);
        let s = ok("A=1 B='x y' cmd arg > out 2>&1 < in");
        let (a, w, r) = simple(&s, 0);
        assert_eq!(a.len(), 2);
        assert_eq!(w.len(), 2);
        assert_eq!(r.len(), 3);
        assert_eq!(r[1].fd, Some(2));
        assert_eq!(r[1].kind, RedirKind::DupOut);
        let s = ok("a; b & c\nd && e || f | g");
        assert_eq!(s.items.len(), 4);
        assert!(s.items[1].background);
        assert_eq!(s.items[3].list.rest.len(), 2);
        assert_eq!(s.items[3].list.rest[1].1.cmds.len(), 2);
        assert!(ok("# just a comment\n\n").items.is_empty());
        assert_eq!(ok("echo a # c\necho b").items.len(), 2);
        assert_eq!(ok("echo a#b").items.len(), 1);
    }

    #[test]
    fn quoting_and_expansions() {
        let s = ok(r#"echo "a $b ${c:-d e} $(f g) `h` $((1+2))" 'x'\ y $'\n' ~/z"#);
        let w = simple(&s, 0).1;
        assert_eq!(w.len(), 5);
        match &w[1].parts[0] {
            WordPart::DQuoted(p) => assert_eq!(p.len(), 10),
            other => panic!("{other:?}"),
        }
        assert!(matches!(w[4].parts[0], WordPart::Tilde));
        ok("echo ${#x} ${x%.*} ${x##*/} ${x/a/b} ${x//a/b} ${x:1:2} ${x^^} ${x:?msg}");
        ok("echo $? $# $@ $* $$ $! $0 $1");
        ok("x=$(echo $(echo nested) )");
        ok("echo \"$(echo \"inner quotes\")\"");
        ok("echo $((1 + (2 * 3)))");
        ok("echo $( (echo sub) )");
    }

    #[test]
    fn compound() {
        ok("if a; then b; elif c; then d; else e; fi");
        ok("if a\nthen\n b\nfi");
        ok("for i in 1 2 3; do echo $i; done");
        ok("for i\ndo echo $i\ndone");
        ok("while read x; do echo $x; done < file");
        ok("until false; do break; done");
        ok("case $x in a|b) echo 1;; *) echo 2;; esac");
        ok("case $x in\n  (a) echo 1 ;;\n  b) ;;\nesac");
        ok("{ a; b; } > out");
        ok("(a; b) | c");
        ok("f() { echo hi; }; f");
        ok("function g { echo hi; }");
        ok("! a | b");
        ok("[[ -f x && $a == b* ]] || echo no");
        ok("(( i++ ))");
        ok("a |& b");
        ok("if true; then (( x = 1 )); fi");
    }

    #[test]
    fn heredocs() {
        let s = ok("cat <<EOF > out\nhello $x\n  world\nEOF\necho after");
        assert_eq!(s.items.len(), 2);
        let r = simple(&s, 0).2;
        assert_eq!(r.len(), 2);
        assert!(matches!(&r[0].target.parts[0], WordPart::DQuoted(p) if p.len() == 3));
        let s = ok("cat <<'EOF'\n$x `y`\nEOF\n");
        let r = simple(&s, 0).2;
        assert!(matches!(&r[0].target.parts[0], WordPart::Quoted(t) if t == "$x `y`\n"));
        let s = ok("cat <<-EOF\n\tindented\n\tEOF\nnext");
        let r = simple(&s, 0).2;
        assert!(matches!(&r[0].target.parts[0], WordPart::DQuoted(p)
            if matches!(&p[0], WordPart::Lit(t) if t == "indented\n")));
        assert_eq!(s.items.len(), 2);
        let s = ok("cat <<A <<B\na\nA\nb\nB\necho x");
        assert_eq!(s.items.len(), 2);
        assert_eq!(simple(&s, 0).2.len(), 2);
        ok("x=$(cat <<EOF\nbody\nEOF\n)\necho $x");
        ok("cat <<EOF\nunterminated");
        ok("cat <<EOF | grep a\nabc\nEOF");
    }

    #[test]
    fn errors() {
        for (src, needle) in [
            ("echo 'abc", "unterminated single quote"),
            ("echo \"abc", "unterminated double quote"),
            ("echo $(abc", "unterminated"),
            ("if true; then", "expected 'fi'"),
            ("fi", "unexpected 'fi'"),
            ("a=(1 2 3)", "arrays"),
            ("echo ${a[0]}", "arrays"),
            ("diff <(a) <(b)", "process substitution"),
            ("for ((i=0;i<3;i++)); do :; done", "C-style for"),
            ("echo ${!x}", "indirect"),
            ("a | | b", "unexpected '|'"),
            ("a &&", "unexpected end of input"),
            ("(a", "unexpected end of input"),
            ("a )", "unexpected ')'"),
            ("; a", "unexpected ';'"),
            ("echo ${x", "unterminated"),
            ("case x in a) b ;& esac", "fall-through"),
            ("select x in a; do :; done", "select"),
        ] {
            match parse(src) {
                Ok(_) => panic!("{src:?} should fail"),
                Err(e) => assert!(e.msg.contains(needle), "{src:?}: {}", e.msg),
            }
        }
        let deep = "( ".repeat(100) + "a" + &" )".repeat(100);
        assert!(parse(&deep).unwrap_err().msg.contains("nested too deeply"));
        // Without spaces `((` starts an arithmetic command.
        let arith = "(".repeat(100) + "a" + &")".repeat(100);
        assert!(matches!(
            parse(&arith).unwrap().items[0].list.first.cmds[0].kind,
            CmdKind::Arith(_)
        ));
        let deep = "$(".repeat(100) + "a" + &")".repeat(100);
        assert!(parse(&deep).unwrap_err().msg.contains("nested too deeply"));
    }
}
