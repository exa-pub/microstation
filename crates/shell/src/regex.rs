//! A small regular-expression engine for `grep`, `sed`, `find -regex` and
//! `[[ =~ ]]`: POSIX basic (BRE) and extended (ERE) syntax plus the common
//! Perl escapes (`\d \w \s \b`), compiled to a Pike VM.
//!
//! Properties that matter on the device: matching time is linear in the text
//! (no backtracking blow-up), memory is proportional to the program size and
//! independent of the text length, and the overall match is leftmost-longest
//! as POSIX requires. Not supported: back-references, look-around.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;

const MAX_INSTS: usize = 600;
const MAX_GROUPS: usize = 9;
const MAX_NEST: u32 = 40;
const UNSET: usize = usize::MAX;

#[derive(Debug, Clone, Copy, Default)]
pub struct Flags {
    /// ERE syntax (`grep -E`, `sed -E`); otherwise BRE.
    pub extended: bool,
    pub icase: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegexError(pub String);

impl core::fmt::Display for RegexError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone)]
enum ClassItem {
    Range(char, char),
    Digit,
    Word,
    Space,
    Alpha,
    Alnum,
    Upper,
    Lower,
    Punct,
    Xdigit,
    Blank,
    Not(Box<ClassItem>),
}

impl ClassItem {
    fn matches(&self, c: char) -> bool {
        match self {
            ClassItem::Range(a, b) => *a <= c && c <= *b,
            ClassItem::Digit => c.is_ascii_digit(),
            ClassItem::Word => c.is_alphanumeric() || c == '_',
            ClassItem::Space => c.is_whitespace(),
            ClassItem::Alpha => c.is_alphabetic(),
            ClassItem::Alnum => c.is_alphanumeric(),
            ClassItem::Upper => c.is_uppercase(),
            ClassItem::Lower => c.is_lowercase(),
            ClassItem::Punct => c.is_ascii_punctuation(),
            ClassItem::Xdigit => c.is_ascii_hexdigit(),
            ClassItem::Blank => c == ' ' || c == '\t',
            ClassItem::Not(i) => !i.matches(c),
        }
    }
}

#[derive(Debug, Clone)]
struct Class {
    neg: bool,
    items: Vec<ClassItem>,
}

impl Class {
    fn matches(&self, c: char, icase: bool) -> bool {
        let mut m = self.items.iter().any(|i| i.matches(c));
        if !m && icase {
            let lo = c.to_lowercase().next().unwrap_or(c);
            let up = c.to_uppercase().next().unwrap_or(c);
            m = self.items.iter().any(|i| i.matches(lo) || i.matches(up));
        }
        m != self.neg
    }
}

#[derive(Debug, Clone)]
enum Node {
    Empty,
    Char(char),
    Any,
    Class(Class),
    Bol,
    Eol,
    WordB,
    NotWordB,
    WordStart,
    WordEnd,
    Group(Box<Node>, Option<u8>),
    Cat(Vec<Node>),
    Alt(Vec<Node>),
    Repeat(Box<Node>, u32, Option<u32>),
}

#[derive(Debug, Clone)]
enum Inst {
    Char(char),
    Any,
    Class(u16),
    Split(u32, u32),
    Jmp(u32),
    Save(u8),
    Bol,
    Eol,
    WordB,
    NotWordB,
    WordStart,
    WordEnd,
    Match,
}

struct Parser<'a> {
    chars: Vec<char>,
    pos: usize,
    ere: bool,
    groups: usize,
    nest: u32,
    _pat: &'a str,
}

type PResult<T> = Result<T, RegexError>;

fn err<T>(msg: &str) -> PResult<T> {
    Err(RegexError(msg.to_string()))
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek2(&self) -> Option<char> {
        self.chars.get(self.pos + 1).copied()
    }

    /// At an alternation operator (`|` in ERE, `\|` in BRE)?
    fn at_alt(&self) -> bool {
        if self.ere {
            self.peek() == Some('|')
        } else {
            self.peek() == Some('\\') && self.peek2() == Some('|')
        }
    }

    /// At a group close (`)` in ERE, `\)` in BRE)?
    fn at_close(&self) -> bool {
        if self.ere {
            self.peek() == Some(')')
        } else {
            self.peek() == Some('\\') && self.peek2() == Some(')')
        }
    }

    fn alt(&mut self) -> PResult<Node> {
        let mut alts = Vec::new();
        alts.push(self.cat()?);
        while self.at_alt() {
            self.pos += if self.ere { 1 } else { 2 };
            alts.push(self.cat()?);
        }
        Ok(if alts.len() == 1 {
            alts.pop().unwrap_or(Node::Empty)
        } else {
            Node::Alt(alts)
        })
    }

    fn cat(&mut self) -> PResult<Node> {
        let mut items = Vec::new();
        let mut first = true;
        while self.pos < self.chars.len() && !self.at_alt() && !self.at_close() {
            let atom = self.atom(first)?;
            let atom = self.repeat(atom)?;
            items.push(atom);
            first = false;
        }
        Ok(match items.len() {
            0 => Node::Empty,
            1 => items.pop().unwrap_or(Node::Empty),
            _ => Node::Cat(items),
        })
    }

    fn number(&mut self) -> Option<u32> {
        let start = self.pos;
        let mut n: u32 = 0;
        while let Some(c) = self.peek() {
            match c.to_digit(10) {
                Some(d) => {
                    n = n.saturating_mul(10).saturating_add(d);
                    self.pos += 1;
                }
                None => break,
            }
        }
        if self.pos == start {
            None
        } else {
            Some(n)
        }
    }

    /// Try to parse an interval body `m}`, `m,}`, `m,n}` (BRE: closing `\}`).
    fn interval(&mut self) -> Option<(u32, Option<u32>)> {
        let save = self.pos;
        let r = (|| {
            let min = self.number();
            let (min, max) = if self.peek() == Some(',') {
                self.pos += 1;
                (min.unwrap_or(0), self.number())
            } else {
                let m = min?;
                (m, Some(m))
            };
            if !self.ere {
                if self.peek() != Some('\\') {
                    return None;
                }
                self.pos += 1;
            }
            if self.peek() != Some('}') {
                return None;
            }
            self.pos += 1;
            if max.is_some_and(|m| m < min) || min > 255 || max.is_some_and(|m| m > 255) {
                return None;
            }
            Some((min, max))
        })();
        if r.is_none() {
            self.pos = save;
        }
        r
    }

    fn repeat(&mut self, mut node: Node) -> PResult<Node> {
        let mut stacked = 0;
        loop {
            stacked += 1;
            if stacked > 6 {
                return err("too many repetition operators in a row");
            }
            let (min, max) = match (self.peek(), self.ere) {
                (Some('*'), _) => {
                    self.pos += 1;
                    (0, None)
                }
                (Some('+'), true) => {
                    self.pos += 1;
                    (1, None)
                }
                (Some('?'), true) => {
                    self.pos += 1;
                    (0, Some(1))
                }
                (Some('{'), true) => {
                    self.pos += 1;
                    match self.interval() {
                        Some(r) => r,
                        None => {
                            // Not an interval: a literal brace.
                            self.pos -= 1;
                            return Ok(node);
                        }
                    }
                }
                (Some('\\'), false) => match self.peek2() {
                    Some('+') => {
                        self.pos += 2;
                        (1, None)
                    }
                    Some('?') => {
                        self.pos += 2;
                        (0, Some(1))
                    }
                    Some('{') => {
                        self.pos += 2;
                        match self.interval() {
                            Some(r) => r,
                            None => return err("invalid interval \\{...\\}"),
                        }
                    }
                    _ => return Ok(node),
                },
                _ => return Ok(node),
            };
            // A lazy marker (`*?`) is accepted and ignored: the overall
            // match is leftmost-longest anyway.
            if self.ere && self.peek() == Some('?') && max != Some(1) {
                self.pos += 1;
            }
            if matches!(
                node,
                Node::Bol
                    | Node::Eol
                    | Node::WordB
                    | Node::NotWordB
                    | Node::WordStart
                    | Node::WordEnd
            ) {
                // Repeating an assertion is the assertion itself (or nothing).
                if min == 0 {
                    node = Node::Empty;
                }
                continue;
            }
            node = Node::Repeat(Box::new(node), min, max);
        }
    }

    fn atom(&mut self, first: bool) -> PResult<Node> {
        let c = match self.peek() {
            Some(c) => c,
            None => return Ok(Node::Empty),
        };
        self.pos += 1;
        match c {
            '.' => Ok(Node::Any),
            '[' => self.class().map(Node::Class),
            '^' if self.ere || first => Ok(Node::Bol),
            '$' if self.ere || self.pos == self.chars.len() || self.at_alt() || self.at_close() => {
                Ok(Node::Eol)
            }
            '*' if !self.ere && first => Ok(Node::Char('*')),
            '*' | '+' | '?' if self.ere && first => {
                // GNU treats a leading repetition operator as a literal.
                Ok(Node::Char(c))
            }
            '(' if self.ere => self.group(),
            '\\' => {
                let e = match self.peek() {
                    Some(e) => e,
                    None => return err("trailing backslash"),
                };
                self.pos += 1;
                match e {
                    '(' if !self.ere => self.group(),
                    'd' => Ok(Node::Class(Class {
                        neg: false,
                        items: alloc::vec![ClassItem::Digit],
                    })),
                    'D' => Ok(Node::Class(Class {
                        neg: true,
                        items: alloc::vec![ClassItem::Digit],
                    })),
                    'w' => Ok(Node::Class(Class {
                        neg: false,
                        items: alloc::vec![ClassItem::Word],
                    })),
                    'W' => Ok(Node::Class(Class {
                        neg: true,
                        items: alloc::vec![ClassItem::Word],
                    })),
                    's' => Ok(Node::Class(Class {
                        neg: false,
                        items: alloc::vec![ClassItem::Space],
                    })),
                    'S' => Ok(Node::Class(Class {
                        neg: true,
                        items: alloc::vec![ClassItem::Space],
                    })),
                    'b' => Ok(Node::WordB),
                    'B' => Ok(Node::NotWordB),
                    '<' => Ok(Node::WordStart),
                    '>' => Ok(Node::WordEnd),
                    'n' => Ok(Node::Char('\n')),
                    't' => Ok(Node::Char('\t')),
                    'r' => Ok(Node::Char('\r')),
                    '1'..='9' => err("back-references are not supported"),
                    other => Ok(Node::Char(other)),
                }
            }
            other => Ok(Node::Char(other)),
        }
    }

    fn group(&mut self) -> PResult<Node> {
        self.nest += 1;
        if self.nest > MAX_NEST {
            return err("regular expression nested too deeply");
        }
        let mut cap = None;
        if self.ere && self.peek() == Some('?') {
            if self.peek2() == Some(':') {
                self.pos += 2;
            } else {
                return err("(?...) constructs are not supported");
            }
        } else {
            self.groups += 1;
            if self.groups <= MAX_GROUPS {
                cap = Some(self.groups as u8);
            }
        }
        let inner = self.alt()?;
        if !self.at_close() {
            return err("unmatched ( or \\(");
        }
        self.pos += if self.ere { 1 } else { 2 };
        self.nest -= 1;
        Ok(Node::Group(Box::new(inner), cap))
    }

    fn class(&mut self) -> PResult<Class> {
        let mut neg = false;
        if self.peek() == Some('^') {
            neg = true;
            self.pos += 1;
        }
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let c = match self.peek() {
                Some(c) => c,
                None => return err("unmatched ["),
            };
            self.pos += 1;
            if c == ']' && !first {
                break;
            }
            first = false;
            if c == '[' && self.peek() == Some(':') {
                let rest: String = self.chars[self.pos + 1..].iter().collect();
                if let Some(end) = rest.find(":]") {
                    let item = match &rest[..end] {
                        "alpha" => ClassItem::Alpha,
                        "digit" => ClassItem::Digit,
                        "alnum" => ClassItem::Alnum,
                        "upper" => ClassItem::Upper,
                        "lower" => ClassItem::Lower,
                        "space" => ClassItem::Space,
                        "blank" => ClassItem::Blank,
                        "punct" => ClassItem::Punct,
                        "xdigit" => ClassItem::Xdigit,
                        _ => return err("unknown character class name"),
                    };
                    items.push(item);
                    self.pos += 1 + rest[..end].chars().count() + 2;
                    continue;
                }
            }
            let mut lo = c;
            if c == '\\' {
                // Perl-style escapes inside brackets (GNU grep treats the
                // backslash literally; scripts written by LLMs expect this).
                match self.peek() {
                    Some('d') => {
                        self.pos += 1;
                        items.push(ClassItem::Digit);
                        continue;
                    }
                    Some('w') => {
                        self.pos += 1;
                        items.push(ClassItem::Word);
                        continue;
                    }
                    Some('s') => {
                        self.pos += 1;
                        items.push(ClassItem::Space);
                        continue;
                    }
                    Some('S') => {
                        self.pos += 1;
                        items.push(ClassItem::Not(Box::new(ClassItem::Space)));
                        continue;
                    }
                    Some('n') => {
                        self.pos += 1;
                        lo = '\n';
                    }
                    Some('t') => {
                        self.pos += 1;
                        lo = '\t';
                    }
                    Some(e @ ('\\' | ']' | '[' | '^' | '-' | '.' | '/')) => {
                        self.pos += 1;
                        lo = e;
                    }
                    _ => {}
                }
            }
            let mut hi = lo;
            if self.peek() == Some('-') && self.peek2().is_some_and(|n| n != ']') {
                self.pos += 1;
                hi = self.peek().unwrap_or(lo);
                self.pos += 1;
                if hi == '\\' {
                    if let Some(e) = self.peek() {
                        hi = e;
                        self.pos += 1;
                    }
                }
                if hi < lo {
                    return err("invalid range end");
                }
            }
            items.push(ClassItem::Range(lo, hi));
        }
        Ok(Class { neg, items })
    }
}

struct Compiler {
    prog: Vec<Inst>,
    classes: Vec<Class>,
    icase: bool,
}

impl Compiler {
    fn emit(&mut self, i: Inst) -> PResult<usize> {
        if self.prog.len() >= MAX_INSTS {
            return err("regular expression too big");
        }
        self.prog.push(i);
        Ok(self.prog.len() - 1)
    }

    fn compile(&mut self, n: &Node) -> PResult<()> {
        match n {
            Node::Empty => {}
            Node::Char(c) => {
                let c = if self.icase {
                    c.to_lowercase().next().unwrap_or(*c)
                } else {
                    *c
                };
                self.emit(Inst::Char(c))?;
            }
            Node::Any => {
                self.emit(Inst::Any)?;
            }
            Node::Class(c) => {
                self.classes.push(c.clone());
                self.emit(Inst::Class((self.classes.len() - 1) as u16))?;
            }
            Node::Bol => {
                self.emit(Inst::Bol)?;
            }
            Node::Eol => {
                self.emit(Inst::Eol)?;
            }
            Node::WordB => {
                self.emit(Inst::WordB)?;
            }
            Node::NotWordB => {
                self.emit(Inst::NotWordB)?;
            }
            Node::WordStart => {
                self.emit(Inst::WordStart)?;
            }
            Node::WordEnd => {
                self.emit(Inst::WordEnd)?;
            }
            Node::Group(inner, cap) => {
                if let Some(i) = cap {
                    self.emit(Inst::Save(i * 2))?;
                }
                self.compile(inner)?;
                if let Some(i) = cap {
                    self.emit(Inst::Save(i * 2 + 1))?;
                }
            }
            Node::Cat(items) => {
                for i in items {
                    self.compile(i)?;
                }
            }
            Node::Alt(alts) => {
                let mut jumps = Vec::new();
                for (k, a) in alts.iter().enumerate() {
                    if k + 1 < alts.len() {
                        let split = self.emit(Inst::Split(0, 0))?;
                        self.compile(a)?;
                        jumps.push(self.emit(Inst::Jmp(0))?);
                        let next = self.prog.len() as u32;
                        self.prog[split] = Inst::Split(split as u32 + 1, next);
                    } else {
                        self.compile(a)?;
                    }
                }
                let end = self.prog.len() as u32;
                for j in jumps {
                    self.prog[j] = Inst::Jmp(end);
                }
            }
            Node::Repeat(inner, min, max) => {
                for _ in 0..*min {
                    self.compile(inner)?;
                }
                match max {
                    None => {
                        let split = self.emit(Inst::Split(0, 0))?;
                        self.compile(inner)?;
                        self.emit(Inst::Jmp(split as u32))?;
                        let end = self.prog.len() as u32;
                        self.prog[split] = Inst::Split(split as u32 + 1, end);
                    }
                    Some(max) => {
                        let mut splits = Vec::new();
                        for _ in *min..*max {
                            splits.push(self.emit(Inst::Split(0, 0))?);
                            self.compile(inner)?;
                        }
                        let end = self.prog.len() as u32;
                        for s in splits {
                            self.prog[s] = Inst::Split(s as u32 + 1, end);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Scratch {
    /// Thread lists: program counters and their capture slots, in priority order.
    pcs: [Vec<u32>; 2],
    caps: [Vec<usize>; 2],
    /// `mark[pc] == generation` when the pc is already on the list being built.
    mark: Vec<u32>,
    generation: u32,
    stack: Vec<Frame>,
    cur: Vec<usize>,
}

#[derive(Clone, Copy)]
enum Frame {
    Explore(u32),
    Restore(u8, usize),
}

/// A compiled regular expression.
pub struct Regex {
    prog: Vec<Inst>,
    classes: Vec<Class>,
    ncap: usize,
    icase: bool,
    /// Set when the pattern is a plain string (fast substring search).
    literal: Option<Vec<u8>>,
    scratch: RefCell<Scratch>,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn decode(text: &[u8], i: usize) -> Option<(char, usize)> {
    let b = *text.get(i)?;
    if b < 0x80 {
        return Some((b as char, i + 1));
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
    if len > 1 && i + len <= text.len() {
        if let Ok(s) = core::str::from_utf8(&text[i..i + len]) {
            if let Some(c) = s.chars().next() {
                return Some((c, i + len));
            }
        }
    }
    // Invalid UTF-8: one byte, as a character nothing literal can match.
    Some((char::REPLACEMENT_CHARACTER, i + 1))
}

fn prev_char(text: &[u8], i: usize) -> Option<char> {
    if i == 0 {
        return None;
    }
    let mut j = i - 1;
    while j > 0 && i - j < 4 && (text[j] & 0xC0) == 0x80 {
        j -= 1;
    }
    match decode(text, j) {
        Some((c, n)) if n == i => Some(c),
        _ => Some(char::REPLACEMENT_CHARACTER),
    }
}

impl Regex {
    pub fn new(pattern: &str, flags: Flags) -> Result<Regex, RegexError> {
        let mut p = Parser {
            chars: pattern.chars().collect(),
            pos: 0,
            ere: flags.extended,
            groups: 0,
            nest: 0,
            _pat: pattern,
        };
        let ast = p.alt()?;
        if p.pos < p.chars.len() {
            return err("unmatched ) or \\)");
        }
        let literal = if flags.icase { None } else { literal_of(&ast) };
        let mut c = Compiler {
            prog: Vec::new(),
            classes: Vec::new(),
            icase: flags.icase,
        };
        c.compile(&ast)?;
        c.emit(Inst::Match)?;
        let ncap = 2 * (p.groups.min(MAX_GROUPS) + 1);
        Ok(Regex {
            prog: c.prog,
            classes: c.classes,
            ncap,
            icase: flags.icase,
            literal,
            scratch: RefCell::new(Scratch::default()),
        })
    }

    /// A regex that matches `text` literally (`grep -F`).
    pub fn literal(text: &str, icase: bool) -> Regex {
        let mut prog: Vec<Inst> = text
            .chars()
            .map(|c| {
                Inst::Char(if icase {
                    c.to_lowercase().next().unwrap_or(c)
                } else {
                    c
                })
            })
            .collect();
        prog.push(Inst::Match);
        Regex {
            prog,
            classes: Vec::new(),
            ncap: 2,
            icase,
            literal: if icase {
                None
            } else {
                Some(text.as_bytes().to_vec())
            },
            scratch: RefCell::new(Scratch::default()),
        }
    }

    /// Number of capture groups (not counting group 0).
    pub fn groups(&self) -> usize {
        self.ncap / 2 - 1
    }

    pub fn is_match(&self, text: &[u8]) -> bool {
        self.find_at(text, 0).is_some()
    }

    /// Leftmost-longest match starting at or after `start`: `(begin, end)`.
    pub fn find_at(&self, text: &[u8], start: usize) -> Option<(usize, usize)> {
        if let Some(lit) = &self.literal {
            if start > text.len() {
                return None;
            }
            if lit.is_empty() {
                return Some((start, start));
            }
            return text[start..]
                .windows(lit.len())
                .position(|w| w == &lit[..])
                .map(|i| (start + i, start + i + lit.len()));
        }
        let mut caps = [UNSET; 2];
        if self.run(text, start, &mut caps) {
            Some((caps[0], caps[1]))
        } else {
            None
        }
    }

    /// As [`find_at`], also filling `caps` with `(begin, end)` byte offsets
    /// of group 0 and the capture groups (`None` for groups that did not
    /// participate).
    pub fn captures_at(
        &self,
        text: &[u8],
        start: usize,
        caps: &mut Vec<Option<(usize, usize)>>,
    ) -> bool {
        let mut raw = alloc::vec![UNSET; self.ncap];
        caps.clear();
        if !self.run(text, start, &mut raw) {
            return false;
        }
        for g in raw.chunks(2) {
            caps.push(if g[0] != UNSET && g[1] != UNSET {
                Some((g[0], g[1]))
            } else {
                None
            });
        }
        true
    }

    fn assert_ok(&self, inst: &Inst, text: &[u8], pos: usize) -> bool {
        let before = prev_char(text, pos).is_some_and(is_word);
        let after = decode(text, pos).is_some_and(|(c, _)| is_word(c));
        match inst {
            Inst::Bol => pos == 0,
            Inst::Eol => pos == text.len(),
            Inst::WordB => before != after,
            Inst::NotWordB => before == after,
            Inst::WordStart => !before && after,
            Inst::WordEnd => before && !after,
            _ => true,
        }
    }

    /// Add the thread at `pc` (and everything reachable through empty
    /// transitions) to list `li`, lowest priority last.
    fn add_thread(&self, s: &mut Scratch, li: usize, pc: u32, text: &[u8], pos: usize) {
        s.stack.clear();
        s.stack.push(Frame::Explore(pc));
        while let Some(f) = s.stack.pop() {
            let pc = match f {
                Frame::Restore(slot, old) => {
                    s.cur[slot as usize] = old;
                    continue;
                }
                Frame::Explore(pc) => pc,
            };
            if s.mark[pc as usize] == s.generation {
                continue;
            }
            s.mark[pc as usize] = s.generation;
            match &self.prog[pc as usize] {
                Inst::Jmp(t) => s.stack.push(Frame::Explore(*t)),
                Inst::Split(a, b) => {
                    s.stack.push(Frame::Explore(*b));
                    s.stack.push(Frame::Explore(*a));
                }
                Inst::Save(slot) => {
                    let slot_us = *slot as usize;
                    if slot_us < s.cur.len() {
                        s.stack.push(Frame::Restore(*slot, s.cur[slot_us]));
                        s.cur[slot_us] = pos;
                    }
                    s.stack.push(Frame::Explore(pc + 1));
                }
                i @ (Inst::Bol
                | Inst::Eol
                | Inst::WordB
                | Inst::NotWordB
                | Inst::WordStart
                | Inst::WordEnd) => {
                    if self.assert_ok(i, text, pos) {
                        s.stack.push(Frame::Explore(pc + 1));
                    }
                }
                _ => {
                    s.pcs[li].push(pc);
                    let cur = core::mem::take(&mut s.cur);
                    s.caps[li].extend_from_slice(&cur);
                    s.cur = cur;
                }
            }
        }
    }

    fn run(&self, text: &[u8], start: usize, out: &mut [usize]) -> bool {
        if start > text.len() {
            return false;
        }
        let ncap = out.len().min(self.ncap).max(2);
        let mut guard = match self.scratch.try_borrow_mut() {
            Ok(g) => g,
            Err(_) => return false,
        };
        let s = &mut *guard;
        s.mark.clear();
        s.mark.resize(self.prog.len(), 0);
        s.generation = 0;
        s.cur.clear();
        s.cur.resize(ncap, UNSET);
        for l in 0..2 {
            s.pcs[l].clear();
            s.caps[l].clear();
        }
        let mut matched = false;
        let mut cl = 0usize;
        let mut pos = start;
        loop {
            // A new attempt starts here unless an earlier start already matched.
            if !matched {
                s.generation += 1;
                // Threads already on the list keep priority: mark them.
                for i in 0..s.pcs[cl].len() {
                    let pc = s.pcs[cl][i] as usize;
                    s.mark[pc] = s.generation;
                }
                for c in s.cur.iter_mut() {
                    *c = UNSET;
                }
                s.cur[0] = pos;
                self.add_thread(s, cl, 0, text, pos);
            }
            let next = decode(text, pos);
            if s.pcs[cl].is_empty() {
                // Nothing can start here (a failed assertion); try further on.
                match next {
                    Some((_, np)) if !matched => {
                        pos = np;
                        continue;
                    }
                    _ => break,
                }
            }
            let nl = 1 - cl;
            s.pcs[nl].clear();
            s.caps[nl].clear();
            s.generation += 1;
            let n = s.pcs[cl].len();
            for t in 0..n {
                let pc = s.pcs[cl][t];
                let cstart = t * ncap;
                if matched && s.caps[cl][cstart] > out[0] {
                    // Starts later than the match we already have.
                    continue;
                }
                let step = match (&self.prog[pc as usize], next) {
                    (Inst::Match, _) => {
                        let st = s.caps[cl][cstart];
                        if !matched || st < out[0] || (st == out[0] && pos > out[1]) {
                            matched = true;
                            out[..ncap].copy_from_slice(&s.caps[cl][cstart..cstart + ncap]);
                            out[1] = pos;
                        }
                        false
                    }
                    (Inst::Char(x), Some((c, _))) => {
                        if self.icase {
                            c.to_lowercase().next().unwrap_or(c) == *x
                        } else {
                            c == *x
                        }
                    }
                    (Inst::Any, Some((c, _))) => c != '\n',
                    (Inst::Class(i), Some((c, _))) => {
                        self.classes[*i as usize].matches(c, self.icase)
                    }
                    _ => false,
                };
                if step {
                    if let Some((_, np)) = next {
                        s.cur.clear();
                        let caps = core::mem::take(&mut s.caps[cl]);
                        s.cur.extend_from_slice(&caps[cstart..cstart + ncap]);
                        s.caps[cl] = caps;
                        self.add_thread(s, nl, pc + 1, text, np);
                    }
                }
            }
            match next {
                Some((_, np)) => pos = np,
                None => break,
            }
            cl = nl;
            if matched && s.pcs[cl].is_empty() {
                break;
            }
        }
        matched
    }
}

/// The literal string a pattern stands for, if it has no operators.
fn literal_of(n: &Node) -> Option<Vec<u8>> {
    let mut out = String::new();
    match n {
        Node::Empty => {}
        Node::Char(c) => out.push(*c),
        Node::Cat(items) => {
            for i in items {
                match i {
                    Node::Char(c) => out.push(*c),
                    _ => return None,
                }
            }
        }
        _ => return None,
    }
    Some(out.into_bytes())
}

/// Expand a `sed`-style replacement (`&`, `\1`..`\9`, `\n`, `\t`, `\\`)
/// for a match described by `caps` into `out`.
pub fn expand_replacement(
    repl: &str,
    text: &[u8],
    caps: &[Option<(usize, usize)>],
    out: &mut Vec<u8>,
) {
    let mut chars = repl.chars();
    let mut buf = [0u8; 4];
    while let Some(c) = chars.next() {
        match c {
            '&' => {
                if let Some(Some((a, b))) = caps.first() {
                    out.extend_from_slice(&text[*a..*b]);
                }
            }
            '\\' => match chars.next() {
                Some(d @ '0'..='9') => {
                    let i = d as usize - '0' as usize;
                    if let Some(Some((a, b))) = caps.get(i) {
                        out.extend_from_slice(&text[*a..*b]);
                    }
                }
                Some('n') => out.push(b'\n'),
                Some('t') => out.push(b'\t'),
                Some(o) => out.extend_from_slice(o.encode_utf8(&mut buf).as_bytes()),
                None => out.push(b'\\'),
            },
            o => out.extend_from_slice(o.encode_utf8(&mut buf).as_bytes()),
        }
    }
}

/// Describe a compile error for a command's stderr.
pub fn describe(e: &RegexError) -> String {
    format!("invalid regular expression: {}", e.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ere(p: &str) -> Regex {
        Regex::new(
            p,
            Flags {
                extended: true,
                icase: false,
            },
        )
        .unwrap()
    }

    fn bre(p: &str) -> Regex {
        Regex::new(p, Flags::default()).unwrap()
    }

    fn find(r: &Regex, t: &str) -> Option<(usize, usize)> {
        r.find_at(t.as_bytes(), 0)
    }

    #[test]
    fn literals_and_basics() {
        assert_eq!(find(&ere("foo"), "a foo b"), Some((2, 5)));
        assert_eq!(find(&ere("fo+"), "a foooo b"), Some((2, 7)));
        assert_eq!(find(&ere("^a.c$"), "abc"), Some((0, 3)));
        assert_eq!(find(&ere("^a.c$"), "abcd"), None);
        assert_eq!(find(&ere("a|ab"), "ab"), Some((0, 2)));
        assert_eq!(find(&ere("(a|ab)(c|bcd)"), "abcd"), Some((0, 4)));
        assert_eq!(find(&ere("x*"), "aaa"), Some((0, 0)));
        assert_eq!(find(&ere("[0-9]+"), "abc 123 45"), Some((4, 7)));
        assert_eq!(find(&ere("[^0-9 ]+$"), "12 ab"), Some((3, 5)));
        assert_eq!(find(&ere("a{2,3}"), "aaaa"), Some((0, 3)));
        assert_eq!(find(&ere("a{2}"), "a aa"), Some((2, 4)));
        assert_eq!(find(&ere("ab?c"), "ac abc"), Some((0, 2)));
        assert_eq!(find(&ere("\\d+\\.\\d+"), "v 1.25"), Some((2, 6)));
        assert_eq!(find(&ere("\\bfoo\\b"), "food foo"), Some((5, 8)));
        assert_eq!(find(&ere("\\w+@\\w+"), "to a@b now"), Some((3, 6)));
        assert_eq!(find(&ere("[[:alpha:]]+"), "12ab3"), Some((2, 4)));
        assert_eq!(find(&ere("при(вет)?"), "о привет"), Some((3, 15)));
        assert_eq!(find(&ere("a.c"), "aяc"), Some((0, 4)));
        assert_eq!(find(&ere("a{x"), "a{x"), Some((0, 3)));
        assert_eq!(find(&ere("(a*)*b"), "aaab"), Some((0, 4)));
        assert_eq!(find(&ere("(a*)*$"), "aaab"), Some((4, 4)));
        assert_eq!(find(&ere(""), "abc"), Some((0, 0)));
        assert_eq!(
            find(&ere("fn\\s+\\w+\\("), "pub fn  main() {"),
            Some((4, 13))
        );
    }

    #[test]
    fn bre_syntax() {
        assert_eq!(find(&bre("a\\+"), "caaat"), Some((1, 4)));
        assert_eq!(find(&bre("a+"), "aa a+"), Some((3, 5)));
        assert_eq!(find(&bre("\\(ab\\)*c"), "ababc"), Some((0, 5)));
        assert_eq!(find(&bre("a\\|b"), "xb"), Some((1, 2)));
        assert_eq!(find(&bre("a\\{2\\}"), "baa"), Some((1, 3)));
        assert_eq!(find(&bre("*a"), "x*a"), Some((1, 3)));
        assert_eq!(find(&bre("a$b"), "a$b"), Some((0, 3)));
        assert_eq!(find(&bre("(x)"), "a(x)"), Some((1, 4)));
        assert_eq!(find(&bre("a|b"), "a|b"), Some((0, 3)));
    }

    #[test]
    fn icase_and_captures() {
        let r = Regex::new(
            "HeLLo [a-z]+",
            Flags {
                extended: true,
                icase: true,
            },
        )
        .unwrap();
        assert_eq!(find(&r, "say hello WORLD"), Some((4, 15)));
        let r = ere("(\\w+)=(\\d+)?;");
        let mut caps = Vec::new();
        assert!(r.captures_at(b"  key=42; x=;", 0, &mut caps));
        assert_eq!(caps, [Some((2, 9)), Some((2, 5)), Some((6, 8))]);
        assert!(r.captures_at(b"  key=42; x=;", 9, &mut caps));
        assert_eq!(caps, [Some((10, 13)), Some((10, 11)), None]);
        let mut out = Vec::new();
        expand_replacement("[\\1:&]\\n", b"  key=42; x=;", &caps, &mut out);
        assert_eq!(out, b"[x:x=;]\n");
    }

    #[test]
    fn errors_and_limits() {
        let f = Flags {
            extended: true,
            icase: false,
        };
        assert!(Regex::new("(a", f).is_err());
        assert!(Regex::new("a)", f).is_err());
        assert!(Regex::new("[a", f).is_err());
        assert!(Regex::new("a\\", f).is_err());
        assert!(Regex::new("(a)\\1", f).is_err());
        assert!(Regex::new("((((((((((a{200}){200}){200}))))))))", f).is_err());
        assert!(Regex::new(&"(".repeat(100), f).is_err());
        // Pathological for backtrackers; linear here.
        let r = ere("(a+)+$");
        let text = "a".repeat(2000) + "b";
        assert!(!r.is_match(text.as_bytes()));
        let r = ere("(x+x+)+y");
        assert!(!r.is_match("x".repeat(3000).as_bytes()));
        // Invalid UTF-8 never panics.
        assert!(ere("a.c").is_match(&[b'a', 0xff, b'c']));
        assert!(!ere("a..c").is_match(&[b'a', 0xe2, b'c']));
    }
}
