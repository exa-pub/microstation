//! Text layout: UTF-8 clusters, word wrap, ellipsis and a light markdown
//! subset, all streaming (no allocation; a layout pass walks the string and
//! hands visual lines to a sink).
//!
//! Wrapping rules (a pragmatic subset of UAX #14 tuned for Russian/English):
//! * break at spaces, after `-`/`/` inside words, anywhere inside a word that
//!   is wider than the line;
//! * never break at a no-break space, before a dash (`—`, `–`), before
//!   closing punctuation, or after a one-letter word (`в`, `к`, `с`, `и`, `a` …),
//!   so prepositions do not dangle at a line end;
//! * emoji sequences (ZWJ, variation selectors, skin tones, flags) collapse
//!   into one placeholder glyph; combining marks and other zero-width
//!   characters are skipped; anything else unsupported draws a small box.

use alloc::string::String;
use alloc::vec::Vec;

use crate::canvas::Canvas;
use crate::color::{Color, Theme};
use crate::font::{Font, BODY, BOLD, GLYPH_EMOJI, GLYPH_TOFU, MONO, SMALL};
use crate::geom::Rect;

/// The faces used by one paragraph.
#[derive(Clone, Copy)]
pub struct Fonts {
    /// Regular text; defines the line height.
    pub regular: &'static Font,
    /// Bold spans and headings.
    pub bold: &'static Font,
    /// Inline code and code blocks.
    pub mono: &'static Font,
}

impl Fonts {
    /// The same face for everything.
    pub const fn one(f: &'static Font) -> Self {
        Self {
            regular: f,
            bold: f,
            mono: f,
        }
    }

    /// 16 px body text with bold and mono companions.
    pub const BODY: Fonts = Fonts {
        regular: &BODY,
        bold: &BOLD,
        mono: &MONO,
    };
    /// 13 px small text.
    pub const SMALL: Fonts = Fonts {
        regular: &SMALL,
        bold: &SMALL,
        mono: &MONO,
    };
}

/// Colours of a paragraph.
#[derive(Clone, Copy)]
pub struct Colors {
    /// Text colour.
    pub fg: Color,
    /// Backdrop the text is blended against.
    pub bg: Color,
    /// Quotes, list markers.
    pub dim: Color,
    /// Accent (kept for callers; links are underlined text now).
    pub accent: Color,
    /// Background of code spans and blocks.
    pub code_bg: Color,
}

impl Colors {
    /// Text of one colour on a backdrop, secondary colours from the theme.
    pub const fn on(th: &Theme, fg: Color, bg: Color) -> Self {
        Self {
            fg,
            bg,
            dim: th.text_dim,
            accent: th.accent,
            code_bg: th.code_bg,
        }
    }
}

/// Horizontal alignment of each visual line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Align {
    /// Flush left.
    #[default]
    Left,
    /// Centred.
    Center,
    /// Flush right.
    Right,
}

/// A paragraph to lay out.
#[derive(Clone, Copy)]
pub struct Para<'a> {
    /// UTF-8 text (`\n` separates lines).
    pub text: &'a str,
    /// Faces.
    pub fonts: Fonts,
    /// Interpret the markdown subset.
    pub md: bool,
    /// Maximum number of visual lines (0 = unlimited); the last one gets an
    /// ellipsis if text remains.
    pub max_lines: u16,
    /// Line alignment.
    pub align: Align,
    /// No space between blocks: every line, a rule too, is a line of the regular face high.
    pub tight: bool,
}

impl<'a> Para<'a> {
    /// Plain text in one face.
    pub const fn plain(text: &'a str, font: &'static Font) -> Self {
        Self {
            text,
            fonts: Fonts::one(font),
            md: false,
            max_lines: 0,
            align: Align::Left,
            tight: false,
        }
    }

    /// Markdown body text.
    pub const fn markdown(text: &'a str) -> Self {
        Self {
            text,
            fonts: Fonts::BODY,
            md: true,
            max_lines: 0,
            align: Align::Left,
            tight: false,
        }
    }

    /// Limit the number of lines.
    pub const fn lines(mut self, n: u16) -> Self {
        self.max_lines = n;
        self
    }

    /// Set the alignment.
    pub const fn align(mut self, a: Align) -> Self {
        self.align = a;
        self
    }
}

/// Result of a layout pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Measure {
    /// Width of the widest line (code blocks and rules report the full width).
    pub w: i32,
    /// Total height.
    pub h: i32,
    /// Number of visual text lines.
    pub lines: u16,
    /// True if `max_lines` cut the text.
    pub truncated: bool,
}

// ---------------------------------------------------------------------------
// Clusters
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Glyph,
    Emoji,
    Space,
    Skip,
    Joiner,
    Regional,
}

fn classify(ch: char) -> Class {
    let c = ch as u32;
    match c {
        0x20 | 0x09 => Class::Space,
        0x200D => Class::Joiner,
        0x1F1E6..=0x1F1FF => Class::Regional,
        // Controls, soft hyphen, combining marks, zero-width and bidi marks,
        // variation selectors, keycap, skin tones, tags.
        0x00..=0x1F
        | 0x7F..=0x9F
        | 0xAD
        | 0x300..=0x36F
        | 0x200B
        | 0x200C
        | 0x200E
        | 0x200F
        | 0x2028..=0x202E
        | 0x2060..=0x2064
        | 0xFEFF
        | 0xFE00..=0xFE0F
        | 0x20E3
        | 0x1F3FB..=0x1F3FF
        | 0xE0000..=0xE007F => Class::Skip,
        0x1F000..=0x1FAFF
        | 0x2600..=0x27BF
        | 0x2B00..=0x2BFF
        | 0x2300..=0x23FF
        | 0x2190..=0x21FF
        | 0x3030
        | 0x303D
        | 0x3297
        | 0x3299 => Class::Emoji,
        _ => Class::Glyph,
    }
}

/// Characters that never start a line (the preceding space does not break).
fn glues_to_previous(ch: char) -> bool {
    matches!(
        ch,
        '—' | '–'
            | '−'
            | '»'
            | '”'
            | '’'
            | ')'
            | ']'
            | '}'
            | '!'
            | '?'
            | ':'
            | ';'
            | ','
            | '.'
            | '…'
            | '%'
            | '₽'
            | '€'
            | '°'
    )
}

/// Inline style of a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    /// Bold span or heading.
    pub bold: bool,
    /// Inline code.
    pub code: bool,
    /// Link text.
    pub link: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokKind {
    Glyph,
    Emoji,
    Space,
}

#[derive(Clone, Copy)]
struct Tok {
    /// Byte offset of the token in the block text.
    at: usize,
    ch: char,
    kind: TokKind,
    style: Style,
}

/// Streaming inline tokenizer: yields visible characters with their style,
/// hiding markdown markers. `Copy`, so a line can be replayed for drawing.
#[derive(Clone, Copy)]
struct Inline<'a> {
    s: &'a str,
    pos: usize,
    md: bool,
    bold: bool,
    ital: bool,
    strike: bool,
    code: bool,
    /// Byte offset of the `]` closing the current link text (0 = none).
    link_end: usize,
    join: bool,
    regional: bool,
}

impl<'a> Inline<'a> {
    fn new(s: &'a str, md: bool) -> Self {
        Self {
            s,
            pos: 0,
            md,
            bold: false,
            ital: false,
            strike: false,
            code: false,
            link_end: 0,
            join: false,
            regional: false,
        }
    }

    /// The state a [`Mark`] keeps: open spans and the cluster state.
    fn flags(&self) -> u16 {
        [
            self.bold,
            self.ital,
            self.strike,
            self.code,
            self.join,
            self.regional,
        ]
        .iter()
        .enumerate()
        .fold(0, |f, (i, &on)| f | (u16::from(on) << i))
    }

    /// The tokenizer of the block `s` where a [`Mark`] was taken.
    fn resume(s: &'a str, md: bool, m: &Mark) -> Self {
        let on = |i: u16| m.flags & (1 << i) != 0;
        Self {
            s,
            pos: (m.pos as usize).min(s.len()),
            md,
            bold: on(0),
            ital: on(1),
            strike: on(2),
            code: on(3),
            link_end: m.link_end as usize,
            join: on(4),
            regional: on(5),
        }
    }

    fn prev_char(&self) -> Option<char> {
        self.s[..self.pos].chars().next_back()
    }

    /// Try to consume a markdown marker at `pos`. Returns true if consumed.
    fn marker(&mut self, ch: char) -> bool {
        let rest = &self.s[self.pos + ch.len_utf8()..];
        if self.code {
            if ch == '`' {
                self.code = false;
                self.pos += 1;
                return true;
            }
            return false;
        }
        match ch {
            '`' => {
                if rest.contains('`') {
                    self.code = true;
                    self.pos += 1;
                    return true;
                }
            }
            '*' | '_' => {
                let prev = self.prev_char();
                let double = rest.starts_with(ch);
                let after = if double {
                    rest[1..].chars().next()
                } else {
                    rest.chars().next()
                };
                let prev_alnum = prev.is_some_and(char::is_alphanumeric);
                let prev_space = prev.is_none_or(char::is_whitespace);
                let next_space = after.is_none_or(char::is_whitespace);
                let next_alnum = after.is_some_and(char::is_alphanumeric);
                // Openers need a word boundary before them (`5*3*2` and snake_case
                // stay intact); `_` also needs one after the closer.
                let can_open = !next_space && !prev_alnum;
                let can_close = !prev_space && (ch == '*' || !next_alnum);
                if double {
                    let pat = if ch == '*' { "**" } else { "__" };
                    if self.bold && can_close {
                        self.bold = false;
                        self.pos += 2;
                        return true;
                    }
                    if !self.bold && can_open && rest[1..].contains(pat) {
                        self.bold = true;
                        self.pos += 2;
                        return true;
                    }
                } else {
                    if self.ital && can_close {
                        self.ital = false;
                        self.pos += 1;
                        return true;
                    }
                    if !self.ital && can_open && rest.contains(ch) {
                        self.ital = true;
                        self.pos += 1;
                        return true;
                    }
                }
            }
            '~' => {
                if rest.starts_with('~') && (self.strike || rest[1..].contains("~~")) {
                    self.strike = !self.strike;
                    self.pos += 2;
                    return true;
                }
            }
            '!' => {
                if rest.starts_with('[') && link_span(rest).is_some() {
                    self.pos += 1;
                    return true;
                }
            }
            '[' => {
                if self.link_end == 0 {
                    if let Some(close) = link_span(&self.s[self.pos..]) {
                        self.link_end = self.pos + close;
                        self.pos += 1;
                        return true;
                    }
                }
            }
            ']' => {
                if self.link_end == self.pos && self.pos != 0 {
                    // Skip `](url)`.
                    let tail = &self.s[self.pos..];
                    let end = tail.find(')').map(|i| i + 1).unwrap_or(tail.len());
                    self.pos += end;
                    self.link_end = 0;
                    return true;
                }
            }
            '\\' if rest
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_punctuation()) =>
            {
                // The escaped character is emitted literally by the caller.
                self.pos += 1;
                return false;
            }
            _ => {}
        }
        false
    }

    fn next(&mut self) -> Option<Tok> {
        loop {
            let mut ch = self.s[self.pos..].chars().next()?;
            if self.md {
                let before = self.pos;
                if self.marker(ch) {
                    continue;
                }
                if self.pos != before {
                    // Backslash escape: take the next character verbatim.
                    ch = self.s[self.pos..].chars().next()?;
                }
            }
            let at = self.pos;
            self.pos += ch.len_utf8();
            let style = Style {
                bold: self.bold,
                code: self.code,
                link: self.link_end != 0,
            };
            let class = classify(ch);
            let was_join = core::mem::replace(&mut self.join, false);
            let was_regional = core::mem::replace(&mut self.regional, false);
            match class {
                Class::Skip => {
                    self.join = was_join;
                    self.regional = was_regional;
                }
                Class::Joiner => self.join = true,
                Class::Space => {
                    return Some(Tok {
                        at,
                        ch: ' ',
                        kind: TokKind::Space,
                        style,
                    })
                }
                Class::Regional => {
                    if !was_regional {
                        self.regional = true;
                        return Some(Tok {
                            at,
                            ch,
                            kind: TokKind::Emoji,
                            style,
                        });
                    }
                }
                Class::Emoji => {
                    if !was_join {
                        return Some(Tok {
                            at,
                            ch,
                            kind: TokKind::Emoji,
                            style,
                        });
                    }
                }
                Class::Glyph => {
                    return Some(Tok {
                        at,
                        ch,
                        kind: TokKind::Glyph,
                        style,
                    })
                }
            }
        }
    }
}

/// If `s` starts with `[text](url)`, the byte offset of the `]`.
fn link_span(s: &str) -> Option<usize> {
    let close = s.find(']')?;
    if close < 2 || s[1..close].contains('[') {
        return None;
    }
    let tail = &s[close + 1..];
    if tail.starts_with('(') && tail.contains(')') {
        Some(close)
    } else {
        None
    }
}

fn font_for(fonts: &Fonts, style: Style, base_bold: bool) -> &'static Font {
    if style.code {
        fonts.mono
    } else if style.bold || base_bold {
        fonts.bold
    } else {
        fonts.regular
    }
}

fn glyph_index(font: &Font, tok: &Tok) -> u16 {
    match font.lookup(tok.ch) {
        Some(i) => i,
        None if tok.kind == TokKind::Emoji => GLYPH_EMOJI,
        None => GLYPH_TOFU,
    }
}

fn advance(fonts: &Fonts, tok: &Tok, base_bold: bool) -> i32 {
    let font = font_for(fonts, tok.style, base_bold);
    match tok.kind {
        TokKind::Space => font.advance(' '),
        _ => font.glyph(glyph_index(font, tok)).adv as i32,
    }
}

// ---------------------------------------------------------------------------
// Line breaking
// ---------------------------------------------------------------------------

struct Broken<'a> {
    /// Tokens with `at < end` belong to the line.
    end: usize,
    width: i32,
    /// Tokenizer state at the start of the next line.
    next: Inline<'a>,
    /// More text of the block follows.
    more: bool,
}

fn break_line<'a>(start: Inline<'a>, fonts: &Fonts, base_bold: bool, max_w: i32) -> Broken<'a> {
    let mut cur = start;
    let mut w = 0;
    let mut count = 0;
    let mut cand: Option<(usize, i32, Inline<'a>)> = None;
    let mut pending: Option<(usize, i32)> = None;
    let mut word_chars = 0u32;
    let mut word_alpha = 0u32;
    let mut prev_single = false;
    loop {
        let before = cur;
        let Some(tok) = cur.next() else {
            let (end, width) = pending.unwrap_or((start.s.len(), w));
            return Broken {
                end,
                width,
                next: cur,
                more: false,
            };
        };
        let adv = advance(fonts, &tok, base_bold);
        if tok.kind == TokKind::Space {
            if pending.is_none() && count > 0 {
                pending = Some((tok.at, w));
                prev_single = word_chars == 1 && word_alpha == 1;
            }
            word_chars = 0;
            word_alpha = 0;
            w += adv;
            continue;
        }
        if let Some((end, pw)) = pending.take() {
            let glue = glues_to_previous(tok.ch) || (prev_single && tok.ch.is_alphabetic());
            if !glue {
                cand = Some((end, pw, before));
            }
        }
        if w + adv > max_w && count > 0 {
            return match cand {
                Some((end, width, next)) => Broken {
                    end,
                    width,
                    next,
                    more: true,
                },
                None => Broken {
                    end: tok.at,
                    width: w,
                    next: before,
                    more: true,
                },
            };
        }
        w += adv;
        count += 1;
        if matches!(tok.ch, '-' | '/' | '‐') && word_chars > 0 && !tok.style.code {
            cand = Some((cur.pos, w, cur));
        }
        word_chars += 1;
        if tok.ch.is_alphabetic() {
            word_alpha += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// Blocks
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Block {
    Text,
    Code,
    Quote,
    Rule,
}

/// One visual line handed to the layout sink.
struct VLine<'a> {
    /// Top of the line box relative to the paragraph top.
    y: i32,
    h: i32,
    /// Left edge of the text relative to the paragraph.
    x: i32,
    start: Inline<'a>,
    end: usize,
    width: i32,
    block: Block,
    fonts: Fonts,
    bold: bool,
    /// List marker drawn left of the first line: text and its x position.
    marker: Option<(&'a str, i32)>,
    /// Cut with an ellipsis within `limit` pixels.
    ellipsis: bool,
    limit: i32,
    /// Byte offset of the line's block (its source line) in the paragraph's text.
    src: usize,
    /// The first visual line of its block.
    first: bool,
}

const LIST_INDENT: i32 = 14;
const QUOTE_INDENT: i32 = 10;
const CODE_PAD: i32 = 6;

/// Split off a markdown list marker: returns (indent level, marker, rest).
fn list_marker(line: &str) -> Option<(i32, &str, &str)> {
    let trimmed = line.trim_start_matches(' ');
    let level = ((line.len() - trimmed.len()) / 2).min(2) as i32;
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    if matches!(first, '-' | '*' | '+' | '•') && chars.next() == Some(' ') {
        return Some((level, "•", &trimmed[first.len_utf8() + 1..]));
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=3).contains(&digits) {
        let tail = &trimmed[digits..];
        if (tail.starts_with(". ") || tail.starts_with(") ")) && tail.len() > 2 {
            return Some((level, &trimmed[..digits + 1], &tail[2..]));
        }
    }
    None
}

fn is_rule(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 3
        && (t.bytes().all(|b| b == b'-')
            || t.bytes().all(|b| b == b'*')
            || t.bytes().all(|b| b == b'_'))
        || (t.starts_with('|')
            && t.len() >= 3
            && t.bytes().all(|b| matches!(b, b'|' | b'-' | b':' | b' ')))
}

/// Walk the paragraph and hand every visual line to `sink`, from the start or from a [`Mark`]
/// of the same paragraph and width, until the sink returns false. (From a mark, the
/// [`Measure`] counts only the lines walked.)
fn layout<'a>(
    p: &Para<'a>,
    width: i32,
    mut from: Option<&Mark>,
    mut sink: impl FnMut(&VLine<'a>) -> bool,
) -> Measure {
    let mut m = Measure::default();
    let mut y = 0;
    let mut in_code = false;
    let mut gap = 0; // pending vertical gap before the next block
    let mut rest = p.text;
    if let Some(r) = from {
        match p.text.get(r.src as usize..) {
            Some(tail) => {
                rest = tail;
                y = r.y;
                in_code = r.flags & MARK_CODE_BLOCK != 0;
            }
            None => from = None,
        }
    }
    let lh = p.fonts.regular.line_height();
    'blocks: while !rest.is_empty() {
        let src = p.text.len() - rest.len();
        let (line, tail) = match rest.find('\n') {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, ""),
        };
        rest = tail;
        let line = line.strip_suffix('\r').unwrap_or(line);

        let mut block = Block::Text;
        let mut fonts = p.fonts;
        let mut bold = false;
        let mut indent = 0;
        let mut marker = None;
        let mut content = line;
        let mut md_inline = p.md;
        if p.md {
            let t = line.trim_start();
            if t.starts_with("```") {
                in_code = !in_code;
                gap = gap.max(3);
                continue;
            }
            if in_code {
                block = Block::Code;
                fonts = Fonts::one(p.fonts.mono);
                indent = CODE_PAD;
                md_inline = false;
            } else if t.is_empty() {
                if y > 0 {
                    gap = gap.max(lh / 2);
                }
                continue;
            } else if is_rule(t) {
                block = Block::Rule;
            } else if t.starts_with('#') {
                let level = t.bytes().take_while(|&b| b == b'#').count();
                if level <= 6 && t[level..].starts_with(' ') {
                    content = t[level..].trim_start();
                    bold = true;
                    if y > 0 {
                        gap = gap.max(4);
                    }
                }
            } else if let Some(q) = t.strip_prefix('>') {
                block = Block::Quote;
                content = q.trim_start();
                indent = QUOTE_INDENT;
            } else if let Some((level, mark, text)) = list_marker(line) {
                let mx = level * LIST_INDENT;
                let mw = if mark == "•" {
                    LIST_INDENT
                } else {
                    measure(fonts.regular, mark) + 5
                };
                marker = Some((mark, mx));
                indent = mx + mw;
                content = text;
            }
        } else if line.is_empty() {
            // Plain text: an empty line still takes a row.
            y += gap;
            gap = 0;
            m.lines += 1;
            y += lh;
            if p.max_lines != 0 && m.lines >= p.max_lines && !rest.trim().is_empty() {
                m.truncated = true;
                break 'blocks;
            }
            continue;
        }

        // (taken up at a mark: its line's top, the gap before the block is in it)
        let resumed = from.take();
        if resumed.is_none() && !p.tight {
            y += gap;
        }
        gap = 0;
        if block == Block::Rule {
            let h = if p.tight { lh } else { 9 };
            let go_on = sink(&VLine {
                y,
                h,
                x: 0,
                start: Inline::new("", false),
                end: 0,
                width,
                block,
                fonts,
                bold,
                marker: None,
                ellipsis: false,
                limit: width,
                src,
                first: true,
            });
            if !go_on {
                break 'blocks;
            }
            y += h;
            m.w = width;
            continue;
        }

        let line_h = fonts.regular.line_height();
        let avail = (width - indent - if block == Block::Code { CODE_PAD } else { 0 }).max(8);
        let (mut it, mut first) = match resumed {
            Some(r) => (
                Inline::resume(content, md_inline, r),
                r.flags & MARK_FIRST != 0,
            ),
            None => (Inline::new(content, md_inline), true),
        };
        loop {
            let b = break_line(it, &fonts, bold, avail);
            m.lines += 1;
            let last_allowed = p.max_lines != 0 && m.lines >= p.max_lines;
            let cut = last_allowed && (b.more || !rest.trim().is_empty());
            let go_on = sink(&VLine {
                y,
                h: line_h,
                x: indent,
                start: it,
                end: if cut { usize::MAX } else { b.end },
                width: b.width,
                block,
                fonts,
                bold,
                marker: if first { marker } else { None },
                ellipsis: cut,
                limit: avail,
                src,
                first,
            });
            if !go_on {
                break 'blocks;
            }
            y += line_h;
            m.w = m.w.max(if block == Block::Code {
                width
            } else {
                indent + b.width
            });
            if cut {
                m.truncated = true;
                break 'blocks;
            }
            if !b.more {
                break;
            }
            it = b.next;
            first = false;
        }
    }
    m.h = y;
    m.w = m.w.min(width);
    m
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Width of a single line of plain text (no wrapping; `\n` is ignored).
pub fn measure(font: &'static Font, s: &str) -> i32 {
    let fonts = Fonts::one(font);
    let mut it = Inline::new(s, false);
    let mut w = 0;
    while let Some(tok) = it.next() {
        w += advance(&fonts, &tok, false);
    }
    w
}

/// Size of a paragraph wrapped to `width`.
pub fn measure_para(p: &Para<'_>, width: i32) -> Measure {
    layout(p, width, None, |_| true)
}

/// A place where the layout of a paragraph can be taken up again: a visual line and the
/// state of the text at its start. [`measure_marks`] makes one for every [`MARK_EVERY`]th
/// line; with them [`draw_para_marked`] lays out only the lines in view of a long paragraph
/// (laying out a whole 32 KiB reply takes most of a frame on the device).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    /// Top of the line from the paragraph's top.
    y: i32,
    /// Byte offset of the line's block (its source line) in the text.
    src: u32,
    /// The tokenizer in the block: position, the end of an open link's text, open spans.
    pos: u32,
    link_end: u32,
    flags: u16,
}

/// Lines between two [`Mark`]s: the most a drawing lays out above the lines in view.
pub const MARK_EVERY: u32 = 8;
const MARK_CODE_BLOCK: u16 = 1 << 8;
const MARK_FIRST: u16 = 1 << 9;
/// Marks are reserved at least this many at a time: a block of 256 bytes or more lives in
/// PSRAM on the device (`firmware/src/mem.rs`), and a paragraph short enough to need none
/// allocates nothing.
const MARKS_MIN: usize = 256usize.div_ceil(core::mem::size_of::<Mark>());

impl Mark {
    fn at(l: &VLine<'_>) -> Self {
        let mut flags = l.start.flags();
        if l.block == Block::Code {
            flags |= MARK_CODE_BLOCK;
        }
        if l.first {
            flags |= MARK_FIRST;
        }
        Self {
            y: l.y,
            src: l.src as u32,
            pos: l.start.pos as u32,
            link_end: l.start.link_end as u32,
            flags,
        }
    }
}

/// [`measure_para`], and the [`Mark`]s of the paragraph for [`draw_para_marked`] (none for a
/// paragraph of up to [`MARK_EVERY`] lines, or one with `max_lines`).
pub fn measure_marks(p: &Para<'_>, width: i32) -> (Measure, Vec<Mark>) {
    let mut marks = Vec::new();
    if p.max_lines != 0 {
        return (measure_para(p, width), marks);
    }
    let mut n = 0u32;
    let m = layout(p, width, None, |l| {
        if n > 0 && n.is_multiple_of(MARK_EVERY) {
            if marks.is_empty() {
                marks.reserve_exact(MARKS_MIN);
            }
            marks.push(Mark::at(l));
        }
        n += 1;
        true
    });
    (m, marks)
}

/// Draw a paragraph with its top-left corner at (`x`, `y`), wrapped to
/// `width`. Lines outside the canvas clip are skipped cheaply.
pub fn draw_para(
    c: &mut Canvas<'_>,
    x: i32,
    y: i32,
    width: i32,
    p: &Para<'_>,
    col: &Colors,
) -> Measure {
    let clip = c.clip();
    layout(p, width, None, |l| {
        draw_line(c, x, y, width, p.align, col, clip, l);
        true
    })
}

/// [`draw_para`] of a paragraph with its [`Mark`]s ([`measure_marks`] at the same width):
/// the layout starts at the last mark above the canvas clip and stops under it. The pixels
/// are those of [`draw_para`].
pub fn draw_para_marked(
    c: &mut Canvas<'_>,
    x: i32,
    y: i32,
    width: i32,
    p: &Para<'_>,
    col: &Colors,
    marks: &[Mark],
) {
    let clip = c.clip();
    let i = marks.partition_point(|m| y + m.y <= clip.y);
    let from = i.checked_sub(1).map(|i| &marks[i]);
    layout(p, width, from, |l| {
        if y + l.y >= clip.bottom() {
            return false;
        }
        draw_line(c, x, y, width, p.align, col, clip, l);
        true
    });
}

/// One visual line of a paragraph drawn at (`x`, `y`), unless it is outside `clip`.
#[allow(clippy::too_many_arguments)]
fn draw_line(
    c: &mut Canvas<'_>,
    x: i32,
    y: i32,
    width: i32,
    align: Align,
    col: &Colors,
    clip: Rect,
    l: &VLine<'_>,
) {
    let top = y + l.y;
    if top + l.h <= clip.y || top >= clip.bottom() {
        return;
    }
    match l.block {
        Block::Rule => {
            c.fill(Rect::new(x, top + l.h / 2, width, 1), col.dim.mix(col.bg, 16));
            return;
        }
        Block::Code => c.fill(Rect::new(x, top, width, l.h), col.code_bg),
        Block::Quote => c.fill(
            Rect::new(x + 1, top + 1, 3, l.h - 2),
            col.dim.mix(col.bg, 12),
        ),
        Block::Text => {}
    }
    let (fg, bg) = match l.block {
        Block::Code => (col.fg, col.code_bg),
        Block::Quote => (col.dim, col.bg),
        _ => (col.fg, col.bg),
    };
    if let Some((mark, mx)) = l.marker {
        let mw = measure(l.fonts.regular, mark);
        let px = if mark == "•" {
            x + mx + (LIST_INDENT - mw) / 2 - 2
        } else {
            x + mx
        };
        draw_tokens(
            c,
            Inline::new(mark, false),
            usize::MAX,
            px,
            top,
            &l.fonts,
            false,
            &Colors {
                fg: col.dim,
                ..*col
            },
            None,
        );
    }
    let shift = match align {
        Align::Left => 0,
        Align::Center => (l.limit - l.width.min(l.limit)) / 2,
        Align::Right => l.limit - l.width.min(l.limit),
    };
    let lx = x + l.x + shift;
    let limit = if l.ellipsis {
        Some(x + l.x + l.limit)
    } else {
        None
    };
    draw_tokens(
        c,
        l.start,
        l.end,
        lx,
        top,
        &l.fonts,
        l.bold,
        &Colors { fg, bg, ..*col },
        limit,
    );
}

/// Draw tokens of one line. With `limit`, stops early and appends `…` so the
/// line ends at or before that x coordinate. Returns the final pen position.
#[allow(clippy::too_many_arguments)]
fn draw_tokens(
    c: &mut Canvas<'_>,
    mut it: Inline<'_>,
    end: usize,
    x: i32,
    top: i32,
    fonts: &Fonts,
    base_bold: bool,
    col: &Colors,
    limit: Option<i32>,
) -> i32 {
    let lh = fonts.regular.line_height();
    let asc = fonts.regular.ascent();
    let mut pen = x;
    let mut key: Option<(*const Font, Color, Color)> = None;
    let mut lut = [Color(0); 16];
    let ell = fonts.regular.advance('…');
    let needs_cut = limit.is_some();
    // Only tools ask for the text itself (`Ui::text_runs`).
    let record = c.wants_text();
    let mut seen = String::new();
    while let Some(tok) = it.next() {
        if tok.at >= end {
            break;
        }
        let font = font_for(fonts, tok.style, base_bold);
        let adv = advance(fonts, &tok, base_bold);
        if needs_cut {
            if let Some(lim) = limit {
                if pen + adv + ell > lim {
                    break;
                }
            }
        }
        if record {
            seen.push(match tok.kind {
                TokKind::Space => ' ',
                TokKind::Emoji => '\u{FFFD}',
                TokKind::Glyph => tok.ch,
            });
        }
        // After the app: inline code is secondary text on a faint tint;
        // links keep the text colour and are underlined.
        let (fg, bg) = if tok.style.code {
            (col.dim, col.bg.mix(col.fg, 2))
        } else {
            (col.fg, col.bg)
        };
        if tok.style.code && bg != col.bg {
            c.fill(Rect::new(pen, top + 1, adv, lh - 2), bg);
        }
        if tok.style.link && !tok.style.code {
            c.fill(Rect::new(pen, top + asc + 2, adv, 1), col.dim);
        }
        if tok.kind != TokKind::Space {
            let k = (font as *const Font, fg, bg);
            if key != Some(k) {
                lut = c.ramp(fg, bg);
                key = Some(k);
            }
            let g = font.glyph(glyph_index(font, &tok));
            font.draw_glyph(c, g, pen, top + asc - font.ascent(), &lut);
        }
        pen += adv;
    }
    if needs_cut {
        let font = fonts.regular;
        let lut = c.ramp(col.fg, col.bg);
        font.draw_glyph(c, font.glyph_for('…'), pen, top, &lut);
        pen += ell;
    }
    if record {
        // Exactly what was drawn: a cut line keeps a space before its `…`.
        if needs_cut {
            seen.push('…');
        } else {
            seen.truncate(seen.trim_end_matches(' ').len());
        }
        c.note_text(
            Rect::new(x, top, pen - x, lh),
            seen,
            crate::font::name_of(fonts.regular),
        );
    }
    pen
}

/// Draw one line of plain text at (`x`, `y` = line top). Returns the end x.
pub fn draw_str(
    c: &mut Canvas<'_>,
    font: &'static Font,
    x: i32,
    y: i32,
    s: &str,
    fg: Color,
    bg: Color,
) -> i32 {
    draw_tokens(
        c,
        Inline::new(s, false),
        usize::MAX,
        x,
        y,
        &Fonts::one(font),
        false,
        &Colors::on(c.th, fg, bg),
        None,
    )
}

/// Draw a single line inside `r`: vertically centred, aligned, and cut with
/// an ellipsis if it does not fit. Returns the drawn width.
pub fn label(
    c: &mut Canvas<'_>,
    r: Rect,
    s: &str,
    font: &'static Font,
    fg: Color,
    bg: Color,
    align: Align,
) -> i32 {
    if !c.visible(r) {
        return 0;
    }
    let fonts = Fonts::one(font);
    let first = s.split('\n').next().unwrap_or("");
    let w = measure(font, first);
    let fits = w <= r.w && first.len() == s.len();
    let shown = if fits { w } else { fit_width(font, first, r.w) };
    let x = match align {
        Align::Left => r.x,
        Align::Center => r.x + (r.w - shown) / 2,
        Align::Right => r.right() - shown,
    };
    let y = r.y + (r.h - font.line_height()) / 2;
    let limit = if fits {
        None
    } else {
        Some(x + r.w.min(shown.max(1)))
    };
    let old = c.push_clip(r);
    draw_tokens(
        c,
        Inline::new(first, false),
        usize::MAX,
        x,
        y,
        &fonts,
        false,
        &Colors::on(c.th, fg, bg),
        limit,
    );
    c.set_clip(old);
    shown
}

/// Width `s` occupies when cut with an ellipsis to at most `max_w`.
fn fit_width(font: &'static Font, s: &str, max_w: i32) -> i32 {
    let fonts = Fonts::one(font);
    let ell = font.advance('…');
    let mut it = Inline::new(s, false);
    let mut w = 0;
    while let Some(tok) = it.next() {
        let adv = advance(&fonts, &tok, false);
        if w + adv + ell > max_w {
            break;
        }
        w += adv;
    }
    w + ell
}

/// One visual line of a laid-out paragraph, for cutting the paragraph into pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineBox {
    /// Top of the line box from the paragraph's top.
    pub y: i32,
    pub h: i32,
    /// Lines of one list or one code block share a number (counted from 0 in the
    /// paragraph); the lines of paragraphs, headings, quotes and rules have none.
    pub group: Option<u16>,
}

/// The line boxes of a paragraph wrapped to `width`, top to bottom.
pub fn line_boxes(p: &Para<'_>, width: i32) -> Vec<LineBox> {
    let mut out: Vec<LineBox> = Vec::new();
    let mut groups = 0u16;
    // (kind of the last line's group, where it ended)
    let mut last: Option<(Block, i32)> = None;
    layout(p, width, None, |l| {
        // A list line is indented text; a code line is code.
        let kind = match l.block {
            Block::Code => Some(Block::Code),
            Block::Text if l.x > 0 => Some(Block::Text),
            _ => None,
        };
        let group = kind.map(|k| {
            // A group goes on while lines of its kind follow without a gap.
            if last != Some((k, l.y)) {
                groups += 1;
            }
            groups - 1
        });
        last = kind.map(|k| (k, l.y + l.h));
        out.push(LineBox {
            y: l.y,
            h: l.h,
            group,
        });
        true
    });
    out
}

/// The visible text of each wrapped line (for tests and diagnostics).
/// A line cut by `max_lines` ends with `…`.
pub fn wrap(p: &Para<'_>, width: i32) -> Vec<String> {
    let mut out = Vec::new();
    layout(p, width, None, |l| {
        let mut s = String::new();
        if l.block == Block::Rule {
            out.push(String::from("---"));
            return true;
        }
        if let Some((mark, _)) = l.marker {
            s.push_str(mark);
            s.push(' ');
        }
        let ell = l.fonts.regular.advance('…');
        let mut it = l.start;
        let mut w = 0;
        let mut cut = false;
        let needs_cut = l.ellipsis;
        while let Some(tok) = it.next() {
            if tok.at >= l.end {
                break;
            }
            let adv = advance(&l.fonts, &tok, l.bold);
            if needs_cut && w + adv + ell > l.limit {
                cut = true;
                break;
            }
            w += adv;
            s.push(if tok.kind == TokKind::Emoji {
                '\u{FFFD}'
            } else {
                tok.ch
            });
        }
        if l.ellipsis || cut {
            while s.ends_with(' ') {
                s.pop();
            }
            s.push('…');
        }
        out.push(s);
        true
    });
    out
}
