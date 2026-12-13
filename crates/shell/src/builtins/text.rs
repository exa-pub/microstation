//! Text commands: grep, sed, cut, sort, uniq, tr, hexdump, xxd, base64,
//! sha256sum, md5sum, tac.
// Without the `extra` tier some commands of this file are not in the command table.
#![cfg_attr(not(feature = "extra"), allow(dead_code))]

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use vfs::{path, Error, FileType, OpenFlags};

use super::{opts, parse_size, Cmd, CmdResult, Stop};
use crate::glob;
use crate::io::{LineReader, Stream};
use crate::regex::{self, expand_replacement, Flags, Regex};

fn escape_ere(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for ch in s.chars() {
        if matches!(
            ch,
            '.' | '[' | ']' | '(' | ')' | '*' | '+' | '?' | '{' | '}' | '|' | '^' | '$' | '\\'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

struct GrepOpts {
    invert: bool,
    count: bool,
    list: bool,
    list_without: bool,
    quiet: bool,
    only: bool,
    number: bool,
    with_name: bool,
    max: u64,
    after: usize,
    before: usize,
    silent_errors: bool,
}

struct GrepState {
    any_match: bool,
    error: bool,
    out: Vec<u8>,
    need_sep: bool,
}

async fn grep_stream(
    c: &Cmd<'_>,
    res: &[Regex],
    o: &GrepOpts,
    src: Stream,
    name: &str,
    st: &mut GrepState,
) -> Result<bool, Stop> {
    let mut lr = c.lines(src);
    let mut line = Vec::new();
    let mut lineno = 0u64;
    let mut matches = 0u64;
    let mut before: VecDeque<(u64, Vec<u8>)> = VecDeque::new();
    let mut after_left = 0usize;
    let mut last_printed = 0u64;
    let prefix = |st: &mut GrepState, n: u64, sep: u8| {
        if o.with_name {
            st.out.extend_from_slice(name.as_bytes());
            st.out.push(sep);
        }
        if o.number {
            st.out.extend_from_slice(n.to_string().as_bytes());
            st.out.push(sep);
        }
    };
    loop {
        let more = match lr.read_line(&mut line).await {
            Ok(m) => m,
            Err(crate::io::IoError::Fs(e)) => {
                if !o.silent_errors {
                    c.err(&format!("grep: {name}: {e}\n")).await;
                }
                st.error = true;
                break;
            }
            Err(e) => return Err(e.into()),
        };
        if !more {
            break;
        }
        lineno += 1;
        let hit = res.iter().any(|r| r.is_match(&line)) != o.invert;
        if hit {
            matches += 1;
            st.any_match = true;
            if o.quiet {
                return Ok(true);
            }
            if o.list || o.list_without {
                break;
            }
            if !o.count {
                if line.contains(&0) {
                    st.out
                        .extend_from_slice(format!("Binary file {name} matches\n").as_bytes());
                    break;
                }
                if (o.before > 0 || o.after > 0)
                    && st.need_sep
                    && last_printed + 1 < lineno - before.len() as u64
                {
                    st.out.extend_from_slice(b"--\n");
                }
                for (n, l) in before.drain(..) {
                    prefix(st, n, b'-');
                    st.out.extend_from_slice(&l);
                    st.out.push(b'\n');
                }
                if o.only && !o.invert {
                    let mut pos = 0;
                    while pos <= line.len() {
                        // The earliest (then longest) match among the patterns.
                        let mut best: Option<(usize, usize)> = None;
                        for r in res {
                            if let Some((a, b)) = r.find_at(&line, pos) {
                                if best.is_none_or(|(ba, bb)| a < ba || (a == ba && b > bb)) {
                                    best = Some((a, b));
                                }
                            }
                        }
                        match best {
                            Some((a, b)) if b > a => {
                                prefix(st, lineno, b':');
                                st.out.extend_from_slice(&line[a..b]);
                                st.out.push(b'\n');
                                pos = b;
                            }
                            Some((_, b)) => pos = b + 1,
                            None => break,
                        }
                    }
                } else {
                    prefix(st, lineno, b':');
                    st.out.extend_from_slice(&line);
                    st.out.push(b'\n');
                }
                last_printed = lineno;
                st.need_sep = true;
                after_left = o.after;
            }
            if matches >= o.max {
                break;
            }
        } else if !o.count && !o.list && !o.list_without && !o.quiet {
            if after_left > 0 {
                after_left -= 1;
                prefix(st, lineno, b'-');
                st.out.extend_from_slice(&line);
                st.out.push(b'\n');
                last_printed = lineno;
            } else if o.before > 0 {
                if before.len() == o.before {
                    before.pop_front();
                }
                before.push_back((lineno, line.clone()));
            }
        }
        if st.out.len() > 512 {
            c.out_bytes(&st.out).await?;
            st.out.clear();
        }
    }
    if o.count {
        if o.with_name {
            st.out.extend_from_slice(format!("{name}:").as_bytes());
        }
        st.out.extend_from_slice(format!("{matches}\n").as_bytes());
    }
    if (o.list && matches > 0) || (o.list_without && matches == 0) {
        st.out.extend_from_slice(format!("{name}\n").as_bytes());
    }
    c.out_bytes(&st.out).await?;
    st.out.clear();
    Ok(false)
}

pub(crate) async fn grep(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(
        c,
        "inrRvclLEFPGwxqoHhsaIUzm:A:B:C:e:f:",
        &[
            "include=",
            "exclude=",
            "exclude-dir=",
            "color",
            "color=",
            "colour",
            "colour=",
            "ignore-case",
            "line-number",
            "invert-match",
            "count",
            "files-with-matches",
            "files-without-match",
            "recursive",
            "extended-regexp",
            "fixed-strings",
            "perl-regexp",
            "basic-regexp",
            "word-regexp",
            "line-regexp",
            "quiet",
            "silent",
            "only-matching",
            "no-filename",
            "with-filename",
            "max-count=",
            "after-context=",
            "before-context=",
            "context=",
            "regexp=",
            "no-messages",
            "text",
            "binary-files="
        ]
    );
    if o.has('f') {
        return c.fail("-f is not supported; give patterns with -e").await;
    }
    let mut args = o.args.clone();
    let mut patterns: Vec<String> = o.vals('e').iter().map(|s| s.to_string()).collect();
    patterns.extend(o.long_vals("regexp").iter().map(|s| s.to_string()));
    if patterns.is_empty() {
        if args.is_empty() {
            return c.usage("usage: grep [OPTION]... PATTERN [FILE]...").await;
        }
        patterns.push(args.remove(0));
    }
    let patterns: Vec<String> = patterns
        .iter()
        .flat_map(|p| p.split('\n').map(|s| s.to_string()).collect::<Vec<_>>())
        .collect();
    let fixed = o.has('F') || o.has_long("fixed-strings") || c.name() == "fgrep";
    let extended = o.has('E')
        || o.has('P')
        || o.has_long("extended-regexp")
        || o.has_long("perl-regexp")
        || matches!(c.name(), "egrep" | "rg");
    let icase = o.has('i') || o.has_long("ignore-case");
    let word = o.has('w') || o.has_long("word-regexp");
    let whole = o.has('x') || o.has_long("line-regexp");
    let mut res = Vec::new();
    for p in &patterns {
        let r = if fixed && !word && !whole {
            Ok(Regex::literal(p, icase))
        } else {
            let (body, ere) = if fixed {
                (escape_ere(p), true)
            } else {
                (p.clone(), extended)
            };
            let wrapped = match (word, whole, ere) {
                (_, true, true) => format!("^({body})$"),
                (_, true, false) => format!("^\\({body}\\)$"),
                (true, false, true) => format!("\\b({body})\\b"),
                (true, false, false) => format!("\\b\\({body}\\)\\b"),
                _ => body,
            };
            Regex::new(
                &wrapped,
                Flags {
                    extended: ere,
                    icase,
                },
            )
        };
        match r {
            Ok(r) => res.push(r),
            Err(e) => {
                c.err(&format!("grep: {}\n", regex::describe(&e))).await;
                return Ok(2);
            }
        }
    }
    let recursive = o.has('r') || o.has('R') || o.has_long("recursive") || c.name() == "rg";
    let num = |short: char, long: &str| -> Option<usize> {
        o.val(short)
            .or(o.long_val(long))
            .and_then(|v| v.parse().ok())
    };
    let ctx = num('C', "context");
    if args.is_empty() && recursive {
        args.push(".".to_string());
    }
    let bare_recursive =
        recursive && o.args.len() <= 1 && args == ["."] && !o.args.iter().any(|a| a == ".");
    let multi = args.len() > 1 || recursive;
    let go = GrepOpts {
        invert: o.has('v') || o.has_long("invert-match"),
        count: o.has('c') || o.has_long("count"),
        list: o.has('l') || o.has_long("files-with-matches"),
        list_without: o.has('L') || o.has_long("files-without-match"),
        quiet: o.has('q') || o.has_long("quiet") || o.has_long("silent"),
        only: o.has('o') || o.has_long("only-matching"),
        number: o.has('n') || o.has_long("line-number") || c.name() == "rg",
        with_name: (multi || o.has('H') || o.has_long("with-filename"))
            && !(o.has('h') || o.has_long("no-filename")),
        max: o
            .val('m')
            .or(o.long_val("max-count"))
            .and_then(|v| v.parse().ok())
            .unwrap_or(u64::MAX),
        after: num('A', "after-context").or(ctx).unwrap_or(0),
        before: num('B', "before-context").or(ctx).unwrap_or(0),
        silent_errors: o.has('s') || o.has_long("no-messages"),
    };
    let includes = o.long_vals("include");
    let excludes = o.long_vals("exclude");
    let exclude_dirs = o.long_vals("exclude-dir");
    let mut st = GrepState {
        any_match: false,
        error: false,
        out: Vec::new(),
        need_sep: false,
    };
    if args.is_empty() {
        grep_stream(
            c,
            &res,
            &go,
            c.io.stdin.clone(),
            "(standard input)",
            &mut st,
        )
        .await?;
    }
    // Depth-first walk; the stack holds display paths in reverse order.
    let mut pending: Vec<(String, bool)> = args.iter().rev().map(|a| (a.clone(), true)).collect();
    while let Some((shown, top)) = pending.pop() {
        if shown == "-" && top {
            if grep_stream(
                c,
                &res,
                &go,
                c.io.stdin.clone(),
                "(standard input)",
                &mut st,
            )
            .await?
            {
                return Ok(0);
            }
            continue;
        }
        let abs = c.path(&shown);
        let m = match c.vfs().stat(&abs).await {
            Ok(m) => m,
            Err(e) => {
                if !go.silent_errors {
                    c.err(&format!("grep: {shown}: {e}\n")).await;
                }
                st.error = true;
                continue;
            }
        };
        match m.kind {
            FileType::Dir => {
                if !recursive {
                    if !go.silent_errors {
                        c.err(&format!("grep: {shown}: Is a directory\n")).await;
                    }
                    st.error = true;
                    continue;
                }
                let mut names: Vec<(String, FileType)> = Vec::new();
                match c.vfs().read_dir(&abs).await {
                    Ok(mut d) => {
                        while let Ok(Some(e)) = d.next().await {
                            names.push((e.name, e.meta.kind));
                            if names.len() > 4096 {
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        c.err(&format!("grep: {shown}: {e}\n")).await;
                        st.error = true;
                    }
                }
                names.sort_by(|a, b| a.0.cmp(&b.0));
                for (n, kind) in names.into_iter().rev() {
                    if kind == FileType::Dir && exclude_dirs.iter().any(|g| glob::glob_match(g, &n))
                    {
                        continue;
                    }
                    let child = if bare_recursive && shown == "." {
                        n
                    } else {
                        path::join(&shown, &n)
                    };
                    pending.push((child, false));
                }
            }
            FileType::Device if !top => {}
            _ => {
                let base = path::basename(&shown);
                if !top
                    && ((!includes.is_empty()
                        && !includes.iter().any(|g| glob::glob_match(g, base)))
                        || excludes.iter().any(|g| glob::glob_match(g, base)))
                {
                    continue;
                }
                let f = match c.vfs().open(&abs, OpenFlags::READ).await {
                    Ok(f) => Stream::File(Rc::new(f)),
                    Err(e) => {
                        if !go.silent_errors {
                            c.err(&format!("grep: {shown}: {e}\n")).await;
                        }
                        st.error = true;
                        continue;
                    }
                };
                let stop = grep_stream(c, &res, &go, f.clone(), &shown, &mut st).await?;
                let _ = f.close().await;
                if stop {
                    return Ok(0);
                }
            }
        }
    }
    Ok(if st.any_match {
        0
    } else if st.error {
        2
    } else {
        1
    })
}

// ---- sed ------------------------------------------------------------------

enum Addr {
    Line(u64),
    Last,
    Re(Box<Regex>),
    /// `first~step`
    Step(u64, u64),
}

enum SedCmd {
    Subst {
        re: Box<Regex>,
        repl: String,
        global: bool,
        print: bool,
        nth: usize,
    },
    Print,
    Delete,
    Quit(i32),
    Append(String),
    Insert(String),
    Change(String),
    LineNo,
    /// `y/abc/xyz/`
    Translit(Vec<(char, char)>),
    Block(Vec<SedRule>),
}

struct SedRule {
    a1: Option<Addr>,
    a2: Option<Addr>,
    negate: bool,
    cmd: SedCmd,
    active: bool,
}

struct SedParser<'a> {
    s: &'a [char],
    pos: usize,
    ere: bool,
    depth: u32,
}

impl SedParser<'_> {
    fn ws(&mut self) {
        while self.pos < self.s.len() && (self.s[self.pos] == ' ' || self.s[self.pos] == '\t') {
            self.pos += 1;
        }
    }

    /// Read up to an unescaped `delim`; `\delim` becomes `delim`, other
    /// escapes are kept for the regex / replacement parser.
    fn delimited(&mut self, delim: char) -> Result<String, String> {
        let mut out = String::new();
        loop {
            let ch = match self.s.get(self.pos) {
                Some(c) => *c,
                None => return Err("unterminated `s' command or address".to_string()),
            };
            self.pos += 1;
            if ch == delim {
                return Ok(out);
            }
            if ch == '\\' {
                match self.s.get(self.pos) {
                    Some(n) if *n == delim => {
                        out.push(delim);
                        self.pos += 1;
                    }
                    Some(n) => {
                        out.push('\\');
                        out.push(*n);
                        self.pos += 1;
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
    }

    fn regex(&self, pat: &str, icase: bool) -> Result<Regex, String> {
        Regex::new(
            pat,
            Flags {
                extended: self.ere,
                icase,
            },
        )
        .map_err(|e| regex::describe(&e))
    }

    fn addr(&mut self) -> Result<Option<Addr>, String> {
        match self.s.get(self.pos) {
            Some('$') => {
                self.pos += 1;
                Ok(Some(Addr::Last))
            }
            Some(c) if c.is_ascii_digit() => {
                let mut n = 0u64;
                while let Some(d) = self.s.get(self.pos).and_then(|c| c.to_digit(10)) {
                    n = n.saturating_mul(10).saturating_add(d as u64);
                    self.pos += 1;
                }
                if self.s.get(self.pos) == Some(&'~') {
                    self.pos += 1;
                    let mut step = 0u64;
                    while let Some(d) = self.s.get(self.pos).and_then(|c| c.to_digit(10)) {
                        step = step.saturating_mul(10).saturating_add(d as u64);
                        self.pos += 1;
                    }
                    return Ok(Some(Addr::Step(n, step)));
                }
                Ok(Some(Addr::Line(n)))
            }
            Some('/') => {
                self.pos += 1;
                let pat = self.delimited('/')?;
                let icase = self.s.get(self.pos) == Some(&'I');
                if icase {
                    self.pos += 1;
                }
                Ok(Some(Addr::Re(Box::new(self.regex(&pat, icase)?))))
            }
            Some('\\') => {
                self.pos += 1;
                let d = *self.s.get(self.pos).ok_or("unexpected end of script")?;
                self.pos += 1;
                let pat = self.delimited(d)?;
                Ok(Some(Addr::Re(Box::new(self.regex(&pat, false)?))))
            }
            _ => Ok(None),
        }
    }

    /// The text argument of a/i/c: the rest of the line.
    fn text_arg(&mut self) -> String {
        self.ws();
        if self.s.get(self.pos) == Some(&'\\') {
            self.pos += 1;
            if self.s.get(self.pos) == Some(&'\n') {
                self.pos += 1;
            }
        }
        let mut out = String::new();
        while let Some(&ch) = self.s.get(self.pos) {
            self.pos += 1;
            if ch == '\n' {
                break;
            }
            if ch == '\\' {
                match self.s.get(self.pos) {
                    Some('n') => {
                        out.push('\n');
                        self.pos += 1;
                    }
                    Some('t') => {
                        out.push('\t');
                        self.pos += 1;
                    }
                    Some(&o) => {
                        out.push(o);
                        self.pos += 1;
                    }
                    None => {}
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    fn rules(&mut self, in_block: bool) -> Result<Vec<SedRule>, String> {
        let mut rules = Vec::new();
        loop {
            while self.pos < self.s.len() && matches!(self.s[self.pos], ' ' | '\t' | '\n' | ';') {
                self.pos += 1;
            }
            if self.pos >= self.s.len() {
                if in_block {
                    return Err("unmatched `{'".to_string());
                }
                return Ok(rules);
            }
            if self.s[self.pos] == '#' {
                while self.pos < self.s.len() && self.s[self.pos] != '\n' {
                    self.pos += 1;
                }
                continue;
            }
            if self.s[self.pos] == '}' {
                if !in_block {
                    return Err("unexpected `}'".to_string());
                }
                self.pos += 1;
                return Ok(rules);
            }
            let a1 = self.addr()?;
            let mut a2 = None;
            self.ws();
            if a1.is_some() && self.s.get(self.pos) == Some(&',') {
                self.pos += 1;
                self.ws();
                if self.s.get(self.pos) == Some(&'+') {
                    return Err("address form addr,+N is not supported".to_string());
                }
                a2 = self.addr()?;
                if a2.is_none() {
                    return Err("unexpected `,'".to_string());
                }
            }
            self.ws();
            let mut negate = false;
            while self.s.get(self.pos) == Some(&'!') {
                negate = !negate;
                self.pos += 1;
                self.ws();
            }
            let cmd = match self.s.get(self.pos) {
                Some(c) => *c,
                None => return Err("missing command".to_string()),
            };
            self.pos += 1;
            let cmd = match cmd {
                's' => {
                    let d = *self.s.get(self.pos).ok_or("unterminated `s' command")?;
                    self.pos += 1;
                    let pat = self.delimited(d)?;
                    let repl = self.delimited(d)?;
                    let (mut global, mut print, mut icase, mut nth) = (false, false, false, 0usize);
                    while let Some(&f) = self.s.get(self.pos) {
                        match f {
                            'g' => global = true,
                            'p' => print = true,
                            'i' | 'I' => icase = true,
                            '0'..='9' => nth = (nth * 10 + f as usize - '0' as usize).min(100_000),
                            'e' | 'w' | 'm' | 'M' => {
                                return Err(format!("unknown option to `s': {f}"))
                            }
                            _ => break,
                        }
                        self.pos += 1;
                    }
                    SedCmd::Subst {
                        re: Box::new(self.regex(&pat, icase)?),
                        repl,
                        global,
                        print,
                        nth,
                    }
                }
                'y' => {
                    let d = *self.s.get(self.pos).ok_or("unterminated `y' command")?;
                    self.pos += 1;
                    let unesc = |s: String| -> Vec<char> {
                        let mut out = Vec::new();
                        let mut it = s.chars();
                        while let Some(ch) = it.next() {
                            if ch == '\\' {
                                match it.next() {
                                    Some('n') => out.push('\n'),
                                    Some('t') => out.push('\t'),
                                    Some(o) => out.push(o),
                                    None => out.push('\\'),
                                }
                            } else {
                                out.push(ch);
                            }
                        }
                        out
                    };
                    let from = unesc(self.delimited(d)?);
                    let to = unesc(self.delimited(d)?);
                    if from.len() != to.len() {
                        return Err("strings for `y' command are different lengths".to_string());
                    }
                    SedCmd::Translit(from.into_iter().zip(to).collect())
                }
                'p' => SedCmd::Print,
                'd' => SedCmd::Delete,
                '=' => SedCmd::LineNo,
                'q' => {
                    self.ws();
                    let mut code = 0i32;
                    while let Some(d) = self.s.get(self.pos).and_then(|c| c.to_digit(10)) {
                        code = code.saturating_mul(10).saturating_add(d as i32);
                        self.pos += 1;
                    }
                    SedCmd::Quit(code)
                }
                'a' => SedCmd::Append(self.text_arg()),
                'i' => SedCmd::Insert(self.text_arg()),
                'c' => SedCmd::Change(self.text_arg()),
                '{' => {
                    self.depth += 1;
                    if self.depth > 8 {
                        return Err("blocks nested too deeply".to_string());
                    }
                    let inner = self.rules(true)?;
                    self.depth -= 1;
                    SedCmd::Block(inner)
                }
                other => {
                    return Err(format!(
                        "command `{other}' is not supported (only s, y, p, d, q, a, i, c, =, {{}})"
                    ))
                }
            };
            rules.push(SedRule {
                a1,
                a2,
                negate,
                cmd,
                active: false,
            });
        }
    }
}

fn addr_matches(a: &Addr, lineno: u64, last: bool, line: &[u8]) -> bool {
    match a {
        Addr::Line(n) => *n == lineno,
        Addr::Last => last,
        Addr::Re(r) => r.is_match(line),
        Addr::Step(first, step) => {
            if *step == 0 {
                lineno == *first
            } else {
                lineno >= *first && (lineno - first).is_multiple_of(*step)
            }
        }
    }
}

/// Apply `s///` to `line`; returns whether a replacement was made.
fn substitute(re: &Regex, repl: &str, global: bool, nth: usize, line: &mut Vec<u8>) -> bool {
    let mut out = Vec::with_capacity(line.len() + 16);
    let mut caps = Vec::new();
    let mut pos = 0;
    let mut count = 0usize;
    let mut changed = false;
    let mut copied = 0;
    while pos <= line.len() && re.captures_at(line, pos, &mut caps) {
        let (a, b) = match caps.first() {
            Some(Some(m)) => *m,
            _ => break,
        };
        count += 1;
        if count >= nth.max(1) {
            out.extend_from_slice(&line[copied..a]);
            expand_replacement(repl, line, &caps, &mut out);
            copied = b;
            changed = true;
            if !global {
                break;
            }
        }
        if b == a {
            // Empty match: step over one character.
            let mut next = b + 1;
            while next < line.len() && (line[next] & 0xC0) == 0x80 {
                next += 1;
            }
            pos = next;
        } else {
            pos = b;
        }
    }
    if changed {
        out.extend_from_slice(&line[copied..]);
        *line = out;
    }
    changed
}

/// Output of sed: remembers whether the last line written lacked its
/// newline, which is then supplied before anything else is written (GNU).
struct SedIo<'a> {
    out: &'a Stream,
    buf: Vec<u8>,
    missing_nl: bool,
}

impl SedIo<'_> {
    fn push(&mut self, data: &[u8], newline: bool) {
        if self.missing_nl {
            self.buf.push(b'\n');
        }
        self.buf.extend_from_slice(data);
        if newline {
            self.buf.push(b'\n');
        }
        self.missing_nl = !newline;
    }

    fn push_raw(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if self.missing_nl {
            self.buf.push(b'\n');
            self.missing_nl = false;
        }
        self.buf.extend_from_slice(data);
    }

    async fn flush_if_big(&mut self) -> Result<(), Stop> {
        if self.buf.len() > 512 {
            self.flush().await?;
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), Stop> {
        self.out.write_all(&self.buf).await?;
        self.buf.clear();
        Ok(())
    }
}

enum SedFlow {
    Next,
    Delete,
    Quit(i32),
}

/// The line being processed.
struct SedLine<'t> {
    cur: Vec<u8>,
    cur_nl: bool,
    lineno: u64,
    last: bool,
    append: Vec<&'t str>,
}

fn sed_apply<'t>(rules: &'t mut [SedRule], x: &mut SedLine<'t>, io: &mut SedIo<'_>) -> SedFlow {
    for r in rules.iter_mut() {
        let hit = match (&r.a1, &r.a2) {
            (None, _) => true,
            (Some(a), None) => addr_matches(a, x.lineno, x.last, &x.cur),
            (Some(a), Some(b)) => {
                if r.active {
                    // The range ends on the line matching the second address.
                    let end = match b {
                        Addr::Line(n) => x.lineno >= *n,
                        other => addr_matches(other, x.lineno, x.last, &x.cur),
                    };
                    if end {
                        r.active = false;
                    }
                    true
                } else if addr_matches(a, x.lineno, x.last, &x.cur) {
                    // A numeric end at or before this line selects just one line.
                    r.active = !matches!(b, Addr::Line(n) if *n <= x.lineno);
                    true
                } else {
                    false
                }
            }
        };
        if hit == r.negate {
            continue;
        }
        let active = r.active;
        match &mut r.cmd {
            SedCmd::Subst {
                re,
                repl,
                global,
                print,
                nth,
            } => {
                if substitute(re, repl, *global, *nth, &mut x.cur) && *print {
                    io.push(&x.cur, true);
                }
            }
            SedCmd::Translit(map) => {
                let text = String::from_utf8_lossy(&x.cur).into_owned();
                let mapped: String = text
                    .chars()
                    .map(|ch| map.iter().find(|(f, _)| *f == ch).map_or(ch, |(_, t)| *t))
                    .collect();
                x.cur = mapped.into_bytes();
            }
            SedCmd::Print => io.push(&x.cur, x.cur_nl),
            SedCmd::LineNo => io.push(x.lineno.to_string().as_bytes(), true),
            SedCmd::Delete => return SedFlow::Delete,
            SedCmd::Quit(code) => return SedFlow::Quit(*code),
            SedCmd::Insert(t) => io.push(t.as_bytes(), true),
            SedCmd::Append(t) => x.append.push(t.as_str()),
            SedCmd::Change(t) => {
                // For a range the text is printed once, at its end.
                if !active {
                    io.push(t.as_bytes(), true);
                }
                return SedFlow::Delete;
            }
            SedCmd::Block(inner) => match sed_apply(inner, x, io) {
                SedFlow::Next => {}
                other => return other,
            },
        }
    }
    SedFlow::Next
}

fn sed_reset(rules: &mut [SedRule]) {
    for r in rules.iter_mut() {
        r.active = false;
        if let SedCmd::Block(inner) = &mut r.cmd {
            sed_reset(inner);
        }
    }
}

/// Run the rules over one input stream. Returns `Some(code)` on `q`.
async fn sed_run(
    rules: &mut [SedRule],
    quiet: bool,
    lr: &mut LineReader,
    lineno: &mut u64,
    is_last_input: bool,
    io: &mut SedIo<'_>,
) -> Result<Option<i32>, Stop> {
    let mut cur = Vec::new();
    let mut next = Vec::new();
    let mut have = lr.read_line(&mut cur).await?;
    let mut cur_nl = lr.had_newline;
    while have {
        let has_next = lr.read_line(&mut next).await?;
        let next_nl = lr.had_newline;
        *lineno += 1;
        let quit = {
            let mut x = SedLine {
                cur: core::mem::take(&mut cur),
                cur_nl,
                lineno: *lineno,
                last: !has_next && is_last_input,
                append: Vec::new(),
            };
            let flow = sed_apply(rules, &mut x, io);
            if !matches!(flow, SedFlow::Delete) && !quiet {
                io.push(&x.cur, x.cur_nl);
            }
            for t in &x.append {
                io.push(t.as_bytes(), true);
            }
            cur = core::mem::take(&mut x.cur);
            match flow {
                SedFlow::Quit(code) => Some(code),
                _ => None,
            }
        };
        io.flush_if_big().await?;
        if quit.is_some() {
            return Ok(quit);
        }
        core::mem::swap(&mut cur, &mut next);
        cur_nl = next_nl;
        have = has_next;
    }
    Ok(None)
}

pub(crate) async fn sed(c: &Cmd<'_>) -> CmdResult {
    // -i may carry a backup suffix (-i.bak), so it is handled by hand.
    let mut in_place: Option<String> = None;
    let mut args: Vec<String> = alloc::vec![c.args[0].clone()];
    for a in &c.args[1..] {
        if a == "-i" || a == "--in-place" {
            in_place = Some(String::new());
        } else if let Some(sfx) = a.strip_prefix("-i").filter(|s| s.starts_with('.')) {
            in_place = Some(sfx.to_string());
        } else if let Some(sfx) = a.strip_prefix("--in-place=") {
            in_place = Some(sfx.to_string());
        } else if a == "-ni" || a == "-in" {
            in_place = Some(String::new());
            args.push("-n".to_string());
        } else if a == "-Ei" || a == "-iE" || a == "-ri" || a == "-ir" {
            in_place = Some(String::new());
            args.push("-E".to_string());
        } else {
            args.push(a.clone());
        }
    }
    let c2 = Cmd {
        sh: c.sh,
        args: &args,
        io: c.io,
    };
    let o = opts!(
        c2,
        "nErse:uz",
        &["quiet", "silent", "regexp-extended", "expression=", "posix"]
    );
    let mut operands = o.args.clone();
    let mut scripts: Vec<String> = o.vals('e').iter().map(|s| s.to_string()).collect();
    scripts.extend(o.long_vals("expression").iter().map(|s| s.to_string()));
    if scripts.is_empty() {
        if operands.is_empty() {
            return c.usage("usage: sed [-n] [-E] [-i] SCRIPT [FILE]...").await;
        }
        scripts.push(operands.remove(0));
    }
    let script: Vec<char> = scripts.join("\n").chars().collect();
    let mut p = SedParser {
        s: &script,
        pos: 0,
        ere: o.has('E') || o.has('r') || o.has_long("regexp-extended"),
        depth: 0,
    };
    let mut rules = match p.rules(false) {
        Ok(r) => r,
        Err(m) => {
            c.err(&format!("sed: {m}\n")).await;
            return Ok(1);
        }
    };
    let quiet = o.has('n') || o.has_long("quiet") || o.has_long("silent");
    let mut status = 0;
    if let Some(suffix) = in_place {
        if operands.is_empty() {
            return c.fail("no input files").await;
        }
        for file in &operands {
            let abs = c.path(file);
            let tmp = format!("{abs}.sed~");
            let src = match c.vfs().open(&abs, OpenFlags::READ).await {
                Ok(f) => Stream::File(Rc::new(f)),
                Err(e) => {
                    c.err(&format!("sed: can't read {file}: {e}\n")).await;
                    status = 2;
                    continue;
                }
            };
            let dst = match c.vfs().open(&tmp, OpenFlags::CREATE_TRUNC).await {
                Ok(f) => Stream::File(Rc::new(f)),
                Err(e) => {
                    c.err(&format!("sed: couldn't open temporary file {tmp}: {e}\n"))
                        .await;
                    status = 4;
                    continue;
                }
            };
            sed_reset(&mut rules);
            let mut lineno = 0;
            let mut lr = c.lines(src.clone());
            let r = {
                let mut io = SedIo {
                    out: &dst,
                    buf: Vec::new(),
                    missing_nl: false,
                };
                let r = sed_run(&mut rules, quiet, &mut lr, &mut lineno, true, &mut io).await;
                let rest = match &r {
                    // After `q` the rest of the file is kept unchanged.
                    Ok(Some(_)) => {
                        let mut rest = lr.take_buffered();
                        let mut buf = [0u8; 256];
                        loop {
                            match src.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => rest.extend_from_slice(&buf[..n]),
                            }
                            if rest.len() > 512 {
                                io.push_raw(&rest);
                                io.flush().await?;
                                rest.clear();
                            }
                        }
                        rest
                    }
                    _ => Vec::new(),
                };
                io.push_raw(&rest);
                let f = io.flush().await;
                r.and_then(|x| f.map(|_| x))
            };
            drop(lr);
            let _ = src.close().await;
            let closed = dst.close().await;
            let failed = match (&r, &closed) {
                (Err(Stop::Io(e)), _) => Some(e.to_string()),
                (_, Err(e)) => Some(e.to_string()),
                _ => None,
            };
            if let Some(msg) = failed {
                let _ = c.vfs().remove(&tmp).await;
                c.err(&format!("sed: couldn't write {file}: {msg}\n")).await;
                status = 4;
                continue;
            }
            if !suffix.is_empty() {
                let _ = c.vfs().rename(&abs, &format!("{abs}{suffix}")).await;
            }
            if let Err(e) = c.vfs().rename(&tmp, &abs).await {
                let _ = c.vfs().remove(&tmp).await;
                c.err(&format!("sed: cannot rename {tmp}: {e}\n")).await;
                status = 4;
            }
        }
        return Ok(status);
    }
    let inputs: Vec<String> = if operands.is_empty() {
        alloc::vec!["-".to_string()]
    } else {
        operands
    };
    let mut io = SedIo {
        out: &c.io.stdout,
        buf: Vec::new(),
        missing_nl: false,
    };
    let mut lineno = 0;
    for (i, file) in inputs.iter().enumerate() {
        let src = match c.open_input(file).await {
            Ok(s) => s,
            Err(e) => {
                io.flush().await?;
                c.err(&format!("sed: can't read {file}: {e}\n")).await;
                status = 2;
                continue;
            }
        };
        let mut lr = c.lines(src.clone());
        let q = sed_run(
            &mut rules,
            quiet,
            &mut lr,
            &mut lineno,
            i + 1 == inputs.len(),
            &mut io,
        )
        .await?;
        drop(lr);
        if file != "-" {
            let _ = src.close().await;
        }
        if let Some(code) = q {
            io.flush().await?;
            return Ok(code);
        }
    }
    io.flush().await?;
    Ok(status)
}

// ---- cut / sort / uniq / tr / tac ---------------------------------------------

/// Parse a cut list (`1,3-5,7-`) into inclusive 1-based ranges.
fn parse_ranges(list: &str) -> Option<Vec<(usize, usize)>> {
    let mut out = Vec::new();
    for part in list.split(',') {
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (
                if a.is_empty() { 1 } else { a.parse().ok()? },
                if b.is_empty() {
                    usize::MAX
                } else {
                    b.parse().ok()?
                },
            ),
            None => {
                let n: usize = part.parse().ok()?;
                (n, n)
            }
        };
        if a == 0 || b < a {
            return None;
        }
        out.push((a, b));
    }
    Some(out)
}

pub(crate) async fn cut(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(
        c,
        "d:f:c:b:sn",
        &[
            "delimiter=",
            "fields=",
            "characters=",
            "bytes=",
            "only-delimited",
            "output-delimiter=",
            "complement"
        ]
    );
    let fields = o.val('f').or(o.long_val("fields"));
    let chars = o
        .val('c')
        .or(o.long_val("characters"))
        .or(o.val('b'))
        .or(o.long_val("bytes"));
    let list = match fields.or(chars) {
        Some(l) => l,
        None => {
            return c
                .usage("you must specify a list of bytes, characters, or fields")
                .await
        }
    };
    let ranges = match parse_ranges(list) {
        Some(r) => r,
        None => return c.fail(&format!("invalid field or range '{list}'")).await,
    };
    let complement = o.has_long("complement");
    let selected = |n: usize| ranges.iter().any(|(a, b)| n >= *a && n <= *b) != complement;
    let delim_s = o.val('d').or(o.long_val("delimiter")).unwrap_or("\t");
    if delim_s.chars().count() != 1 {
        return c.fail("the delimiter must be a single character").await;
    }
    let out_delim = o.long_val("output-delimiter").unwrap_or(delim_s);
    let only_delimited = o.has('s') || o.has_long("only-delimited");
    let inputs: Vec<String> = if o.args.is_empty() {
        alloc::vec!["-".to_string()]
    } else {
        o.args.clone()
    };
    let mut status = 0;
    let mut out = Vec::new();
    for file in &inputs {
        let src = match c.open_input(file).await {
            Ok(s) => s,
            Err(e) => {
                c.err(&format!("cut: {file}: {e}\n")).await;
                status = 1;
                continue;
            }
        };
        let mut lr = c.lines(src.clone());
        let mut line = Vec::new();
        while lr.read_line(&mut line).await? {
            let text = String::from_utf8_lossy(&line);
            if fields.is_some() {
                if !text.contains(delim_s) {
                    if !only_delimited {
                        out.extend_from_slice(&line);
                        out.push(b'\n');
                    }
                } else {
                    let mut first = true;
                    for (i, f) in text.split(delim_s).enumerate() {
                        if selected(i + 1) {
                            if !first {
                                out.extend_from_slice(out_delim.as_bytes());
                            }
                            first = false;
                            out.extend_from_slice(f.as_bytes());
                        }
                    }
                    out.push(b'\n');
                }
            } else {
                let mut buf = [0u8; 4];
                for (i, ch) in text.chars().enumerate() {
                    if selected(i + 1) {
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                }
                out.push(b'\n');
            }
            if out.len() > 512 {
                c.out_bytes(&out).await?;
                out.clear();
            }
        }
        drop(lr);
        if file != "-" {
            let _ = src.close().await;
        }
    }
    c.out_bytes(&out).await?;
    Ok(status)
}

/// All lines of some inputs in one buffer plus an index (8 bytes per line),
/// which is far smaller than one allocation per line.
struct Lines {
    data: Vec<u8>,
    idx: Vec<(u32, u32)>,
}

impl Lines {
    fn get(&self, i: &(u32, u32)) -> &[u8] {
        &self.data[i.0 as usize..(i.0 + i.1) as usize]
    }
}

/// Read all lines of the inputs into memory, bounded by the sort limit
/// (which counts the text, the index and the sort's scratch space).
async fn read_all_lines(c: &Cmd<'_>, inputs: &[String]) -> Result<Result<Lines, String>, Stop> {
    let limit = c.limits().sort_max;
    let mut lines = Lines {
        data: Vec::new(),
        idx: Vec::new(),
    };
    for file in inputs {
        let src = match c.open_input(file).await {
            Ok(s) => s,
            Err(e) => return Ok(Err(format!("{file}: {e}"))),
        };
        let mut lr = c.lines(src.clone());
        let mut line = Vec::new();
        while lr.read_line(&mut line).await? {
            if lines.data.len() + line.len() + (lines.idx.len() + 1) * 12 > limit {
                return Ok(Err(format!(
                    "input too large to hold in memory (limit {limit} bytes)"
                )));
            }
            // Grow in steps instead of doubling.
            if lines.data.capacity() - lines.data.len() < line.len() {
                lines.data.reserve_exact(line.len().max(4096));
            }
            if lines.idx.capacity() == lines.idx.len() {
                lines.idx.reserve_exact(256);
            }
            lines.idx.push((lines.data.len() as u32, line.len() as u32));
            lines.data.extend_from_slice(&line);
        }
        drop(lr);
        if file != "-" {
            let _ = src.close().await;
        }
    }
    Ok(Ok(lines))
}

/// Leading number of a string as GNU `sort -n` sees it (0 if none).
fn leading_number(s: &[u8]) -> f64 {
    let t = core::str::from_utf8(s).unwrap_or("").trim_start();
    let mut end = 0;
    let b = t.as_bytes();
    if end < b.len() && b[end] == b'-' {
        end += 1;
    }
    while end < b.len() && b[end].is_ascii_digit() {
        end += 1;
    }
    if end < b.len() && b[end] == b'.' {
        end += 1;
        while end < b.len() && b[end].is_ascii_digit() {
            end += 1;
        }
    }
    t[..end].parse::<f64>().unwrap_or(0.0)
}

pub(crate) async fn sort(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(
        c,
        "rnufbsVhgck:t:o:",
        &[
            "reverse",
            "numeric-sort",
            "unique",
            "ignore-case",
            "key=",
            "field-separator=",
            "output=",
            "stable"
        ]
    );
    if o.has('c') || o.has('V') || o.has('h') || o.has('g') {
        return c.fail("options -c, -V, -h and -g are not supported").await;
    }
    let reverse = o.has('r') || o.has_long("reverse");
    let numeric = o.has('n') || o.has_long("numeric-sort");
    let unique = o.has('u') || o.has_long("unique");
    let fold = o.has('f') || o.has_long("ignore-case");
    let sep: Option<u8> = o
        .val('t')
        .or(o.long_val("field-separator"))
        .and_then(|s| s.bytes().next());
    // -k F[,G][flags]: fields F..G (1-based), default to end of line.
    struct Key {
        start: usize,
        end: usize,
        numeric: bool,
        reverse: bool,
        fold: bool,
    }
    let mut keys: Vec<Key> = Vec::new();
    for k in o.vals('k').into_iter().chain(o.long_vals("key")) {
        let (a, b) = match k.split_once(',') {
            Some((a, b)) => (a, Some(b)),
            None => (k, None),
        };
        let num = |s: &str| -> Option<usize> {
            let digits: String = s.chars().take_while(|ch| ch.is_ascii_digit()).collect();
            digits.parse().ok()
        };
        let start = match num(a) {
            Some(n) if n > 0 => n,
            _ => return c.fail(&format!("invalid key '{k}'")).await,
        };
        let end = b.and_then(num).unwrap_or(usize::MAX);
        // Without flags of its own a key inherits the global ones.
        let own = k.contains(['n', 'r', 'f', 'b']);
        keys.push(Key {
            start,
            end,
            numeric: if own { k.contains('n') } else { numeric },
            reverse: if own { k.contains('r') } else { reverse },
            fold: if own { k.contains('f') } else { fold },
        });
    }
    let inputs: Vec<String> = if o.args.is_empty() {
        alloc::vec!["-".to_string()]
    } else {
        o.args.clone()
    };
    let lines = match read_all_lines(c, &inputs).await? {
        Ok(l) => l,
        Err(m) => return c.fail(&m).await,
    };
    let field = |line: &[u8], start: usize, end: usize| -> (usize, usize) {
        // Field boundaries: at the separator, or at blank-to-nonblank transitions.
        let mut n = 1;
        let mut a = line.len();
        let mut b = line.len();
        let mut i = 0;
        let mut field_start = 0;
        while i <= line.len() {
            let at_end = i == line.len();
            let boundary = match sep {
                Some(s) => !at_end && line[i] == s,
                None => {
                    !at_end
                        && (line[i] == b' ' || line[i] == b'\t')
                        && i > 0
                        && line[i - 1] != b' '
                        && line[i - 1] != b'\t'
                }
            };
            if boundary || at_end {
                if n == start {
                    a = field_start;
                }
                if n == end || at_end {
                    b = i;
                    if n >= start {
                        break;
                    }
                }
                n += 1;
                field_start = if sep.is_some() { i + 1 } else { i };
            }
            i += 1;
        }
        (a.min(b), b)
    };
    let compare = |x: &[u8], y: &[u8], numeric: bool, fold: bool| -> core::cmp::Ordering {
        if numeric {
            leading_number(x)
                .partial_cmp(&leading_number(y))
                .unwrap_or(core::cmp::Ordering::Equal)
        } else if fold {
            let fx = x.iter().map(|b| b.to_ascii_uppercase());
            let fy = y.iter().map(|b| b.to_ascii_uppercase());
            fx.cmp(fy)
        } else {
            x.cmp(y)
        }
    };
    let stable = o.has('s') || o.has_long("stable");
    let key_cmp = |x: &[u8], y: &[u8]| -> core::cmp::Ordering {
        if keys.is_empty() {
            let o = compare(x, y, numeric, fold);
            return if reverse { o.reverse() } else { o };
        }
        for k in &keys {
            let (xa, xb) = field(x, k.start, k.end);
            let (ya, yb) = field(y, k.start, k.end);
            let o = compare(&x[xa..xb], &y[ya..yb], k.numeric, k.fold);
            if o != core::cmp::Ordering::Equal {
                return if k.reverse { o.reverse() } else { o };
            }
        }
        core::cmp::Ordering::Equal
    };
    let Lines { data, mut idx } = lines;
    let text = |i: &(u32, u32)| -> &[u8] { &data[i.0 as usize..(i.0 + i.1) as usize] };
    idx.sort_by(|a, b| {
        let (x, y) = (text(a), text(b));
        let o = key_cmp(x, y);
        if o == core::cmp::Ordering::Equal && !unique && !stable {
            // GNU's last-resort comparison: the whole line, bytewise.
            let o = x.cmp(y);
            return if reverse { o.reverse() } else { o };
        }
        o
    });
    if unique {
        idx.dedup_by(|b, a| key_cmp(text(a), text(b)) == core::cmp::Ordering::Equal);
    }
    let dst = match o.val('o').or(o.long_val("output")) {
        Some(file) => match c.vfs().open(&c.path(file), OpenFlags::CREATE_TRUNC).await {
            Ok(f) => Stream::File(Rc::new(f)),
            Err(e) => return c.fail(&format!("open failed: {file}: {e}")).await,
        },
        None => c.io.stdout.clone(),
    };
    let mut out = Vec::new();
    for i in &idx {
        out.extend_from_slice(text(i));
        out.push(b'\n');
        if out.len() > 512 {
            dst.write_all(&out).await?;
            out.clear();
        }
    }
    dst.write_all(&out).await?;
    if o.val('o').or(o.long_val("output")).is_some() {
        dst.close().await?;
    }
    Ok(0)
}

pub(crate) async fn tac(c: &Cmd<'_>) -> CmdResult {
    let inputs: Vec<String> = if c.args.len() < 2 {
        alloc::vec!["-".to_string()]
    } else {
        c.args[1..].to_vec()
    };
    let lines = match read_all_lines(c, &inputs).await? {
        Ok(l) => l,
        Err(m) => return c.fail(&m).await,
    };
    let mut out = Vec::new();
    for i in lines.idx.iter().rev() {
        out.extend_from_slice(lines.get(i));
        out.push(b'\n');
        if out.len() > 512 {
            c.out_bytes(&out).await?;
            out.clear();
        }
    }
    c.out_bytes(&out).await?;
    Ok(0)
}

pub(crate) async fn uniq(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "cdui", &["count", "repeated", "unique", "ignore-case"]);
    let (count, dup, uniq_only, icase) = (
        o.has('c') || o.has_long("count"),
        o.has('d') || o.has_long("repeated"),
        o.has('u') || o.has_long("unique"),
        o.has('i') || o.has_long("ignore-case"),
    );
    let src = match o.args.first() {
        Some(f) => match c.open_input(f).await {
            Ok(s) => s,
            Err(e) => return c.fail(&format!("{f}: {e}")).await,
        },
        None => c.io.stdin.clone(),
    };
    let dst = match o.args.get(1) {
        Some(f) => match c.vfs().open(&c.path(f), OpenFlags::CREATE_TRUNC).await {
            Ok(f) => Stream::File(Rc::new(f)),
            Err(e) => return c.fail(&format!("{f}: {e}")).await,
        },
        None => c.io.stdout.clone(),
    };
    let mut lr = c.lines(src.clone());
    let mut prev: Option<Vec<u8>> = None;
    let mut n = 0u64;
    let mut line = Vec::new();
    let mut out = Vec::new();
    loop {
        let more = lr.read_line(&mut line).await?;
        let same = match (&prev, more) {
            (Some(p), true) => {
                if icase {
                    p.eq_ignore_ascii_case(&line)
                } else {
                    *p == line
                }
            }
            _ => false,
        };
        if same {
            n += 1;
            continue;
        }
        if let Some(p) = &prev {
            let show = if dup {
                n > 1
            } else if uniq_only {
                n == 1
            } else {
                true
            };
            if show {
                if count {
                    out.extend_from_slice(format!("{n:>7} ").as_bytes());
                }
                out.extend_from_slice(p);
                out.push(b'\n');
                if out.len() > 512 {
                    dst.write_all(&out).await?;
                    out.clear();
                }
            }
        }
        if !more {
            break;
        }
        prev = Some(line.clone());
        n = 1;
    }
    dst.write_all(&out).await?;
    drop(lr);
    if o.args.first().is_some_and(|f| f != "-") {
        let _ = src.close().await;
    }
    if o.args.get(1).is_some() {
        dst.close().await?;
    }
    Ok(0)
}

/// Expand a `tr` set (`a-z`, `[:upper:]`, `\n`, `\012`) into bytes.
fn tr_set(spec: &str) -> Result<Vec<u8>, String> {
    let b = spec.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let unescape = |i: &mut usize| -> u8 {
        let ch = b[*i];
        if ch != b'\\' || *i + 1 >= b.len() {
            *i += 1;
            return ch;
        }
        *i += 1;
        let e = b[*i];
        if (b'0'..=b'7').contains(&e) {
            let mut v = 0u32;
            let mut n = 0;
            while n < 3 && *i < b.len() && (b'0'..=b'7').contains(&b[*i]) {
                v = v * 8 + (b[*i] - b'0') as u32;
                *i += 1;
                n += 1;
            }
            return v as u8;
        }
        *i += 1;
        match e {
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            b'a' => 7,
            b'b' => 8,
            b'f' => 12,
            b'v' => 11,
            o => o,
        }
    };
    while i < b.len() {
        if b[i] == b'[' && b.get(i + 1) == Some(&b':') {
            if let Some(end) = spec[i + 2..].find(":]") {
                let name = &spec[i + 2..i + 2 + end];
                let test: fn(u8) -> bool = match name {
                    "upper" => |c| c.is_ascii_uppercase(),
                    "lower" => |c| c.is_ascii_lowercase(),
                    "digit" => |c| c.is_ascii_digit(),
                    "alpha" => |c| c.is_ascii_alphabetic(),
                    "alnum" => |c| c.is_ascii_alphanumeric(),
                    "space" => |c| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 11 | 12),
                    "blank" => |c| c == b' ' || c == b'\t',
                    "punct" => |c| c.is_ascii_punctuation(),
                    "xdigit" => |c| c.is_ascii_hexdigit(),
                    "cntrl" => |c| c.is_ascii_control(),
                    "print" => |c| (32..127).contains(&c),
                    "graph" => |c| (33..127).contains(&c),
                    _ => return Err(format!("invalid character class '{name}'")),
                };
                out.extend((0u8..=255).filter(|c| test(*c)));
                i += end + 4;
                continue;
            }
        }
        let lo = unescape(&mut i);
        if i + 1 < b.len() && b[i] == b'-' {
            i += 1;
            let hi = unescape(&mut i);
            if hi < lo {
                return Err(format!(
                    "range-endpoints of '{}-{}' are in reverse collating sequence order",
                    lo as char, hi as char
                ));
            }
            out.extend(lo..=hi);
        } else {
            out.push(lo);
        }
    }
    Ok(out)
}

pub(crate) async fn tr(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "dscCt", &["delete", "squeeze-repeats", "complement"]);
    let delete = o.has('d') || o.has_long("delete");
    let squeeze = o.has('s') || o.has_long("squeeze-repeats");
    let complement = o.has('c') || o.has('C') || o.has_long("complement");
    if o.args.is_empty() {
        return c.usage("missing operand").await;
    }
    let mut set1 = match tr_set(&o.args[0]) {
        Ok(s) => s,
        Err(m) => return c.fail(&m).await,
    };
    if complement {
        set1 = (0u8..=255).filter(|b| !set1.contains(b)).collect();
    }
    let set2 = match o.args.get(1) {
        Some(s) => match tr_set(s) {
            Ok(s) => s,
            Err(m) => return c.fail(&m).await,
        },
        None => Vec::new(),
    };
    if !delete && !squeeze && set2.is_empty() {
        return c
            .usage(&format!("missing operand after '{}'", o.args[0]))
            .await;
    }
    let mut map: [u8; 256] = core::array::from_fn(|i| i as u8);
    let mut del = [false; 256];
    let mut sq = [false; 256];
    if delete {
        for b in &set1 {
            del[*b as usize] = true;
        }
        if squeeze {
            for b in &set2 {
                sq[*b as usize] = true;
            }
        }
    } else if !set2.is_empty() {
        for (i, b) in set1.iter().enumerate() {
            let t = set2.get(i).or(set2.last()).copied().unwrap_or(*b);
            map[*b as usize] = t;
        }
        if squeeze {
            for b in &set2 {
                sq[*b as usize] = true;
            }
        }
    } else {
        for b in &set1 {
            sq[*b as usize] = true;
        }
    }
    let mut buf = alloc::vec![0u8; 512];
    let mut out = Vec::with_capacity(512);
    let mut last: Option<u8> = None;
    loop {
        let n = c.io.stdin.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        out.clear();
        for &b in &buf[..n] {
            if del[b as usize] {
                continue;
            }
            let t = map[b as usize];
            if sq[t as usize] && last == Some(t) {
                continue;
            }
            last = Some(t);
            out.push(t);
        }
        c.out_bytes(&out).await?;
    }
    Ok(0)
}

// ---- binary tools --------------------------------------------------------------

/// Open the single optional file operand (or stdin), positioned at `skip`.
async fn open_skipped(
    c: &Cmd<'_>,
    file: Option<&String>,
    skip: u64,
) -> Result<Result<Stream, String>, Stop> {
    let src = match file {
        Some(f) => match c.open_input(f).await {
            Ok(s) => s,
            Err(e) => return Ok(Err(format!("{f}: {e}"))),
        },
        None => c.io.stdin.clone(),
    };
    if skip > 0 {
        let seeked = match src.as_file() {
            Some(f) => f.seek(vfs::SeekFrom::Start(skip)).await.is_ok(),
            None => false,
        };
        if !seeked {
            let mut left = skip;
            let mut buf = [0u8; 256];
            while left > 0 {
                let want = left.min(buf.len() as u64) as usize;
                let n = src.read(&mut buf[..want]).await?;
                if n == 0 {
                    break;
                }
                left -= n as u64;
            }
        }
    }
    Ok(Ok(src))
}

/// Read exactly `buf.len()` bytes unless the input ends.
async fn read_block(src: &Stream, buf: &mut [u8]) -> Result<usize, Stop> {
    let mut n = 0;
    while n < buf.len() {
        let k = src.read(&mut buf[n..]).await?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(n)
}

pub(crate) async fn hexdump(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "Cvn:s:xe:", &[]);
    if o.has('e') {
        return c.fail("-e format strings are not supported; use -C").await;
    }
    let canonical = o.has('C') || c.name() == "hd";
    let limit = match o.val('n') {
        Some(n) => match parse_size(n) {
            Some(v) => v,
            None => return c.fail(&format!("invalid length '{n}'")).await,
        },
        None => u64::MAX,
    };
    let skip = match o.val('s') {
        Some(n) => match parse_size(n) {
            Some(v) => v,
            None => return c.fail(&format!("invalid offset '{n}'")).await,
        },
        None => 0,
    };
    let src = match open_skipped(c, o.args.first(), skip).await? {
        Ok(s) => s,
        Err(m) => return c.fail(&m).await,
    };
    let mut off = skip;
    let mut left = limit;
    let mut block = [0u8; 16];
    let mut prev: Option<[u8; 16]> = None;
    let mut starred = false;
    let mut out = String::new();
    loop {
        let want = left.min(16) as usize;
        let n = if want == 0 {
            0
        } else {
            read_block(&src, &mut block[..want]).await?
        };
        if n == 0 {
            break;
        }
        left -= n as u64;
        if n == 16 && prev == Some(block) && !o.has('v') {
            if !starred {
                out.push_str("*\n");
                starred = true;
            }
            off += 16;
            continue;
        }
        starred = false;
        prev = if n == 16 { Some(block) } else { None };
        if canonical {
            out.push_str(&format!("{off:08x}  "));
            for (i, b) in block.iter().enumerate() {
                if i < n {
                    out.push_str(&format!("{b:02x} "));
                } else {
                    out.push_str("   ");
                }
                if i == 7 {
                    out.push(' ');
                }
            }
            out.push_str(" |");
            for b in &block[..n] {
                out.push(if (32..127).contains(b) {
                    *b as char
                } else {
                    '.'
                });
            }
            out.push_str("|\n");
        } else {
            out.push_str(&format!("{off:07x}"));
            let mut i = 0;
            while i < n {
                let lo = block[i] as u16;
                let hi = if i + 1 < n { block[i + 1] as u16 } else { 0 };
                out.push_str(&format!(" {:04x}", (hi << 8) | lo));
                i += 2;
            }
            // A short last line is padded to the full width.
            while i < 16 {
                out.push_str("     ");
                i += 2;
            }
            out.push('\n');
        }
        off += n as u64;
        if out.len() > 512 {
            c.out(&out).await?;
            out.clear();
        }
    }
    if off > skip || skip > 0 {
        if canonical {
            out.push_str(&format!("{off:08x}\n"));
        } else {
            out.push_str(&format!("{off:07x}\n"));
        }
    }
    c.out(&out).await?;
    if o.args.first().is_some_and(|f| f != "-") {
        let _ = src.close().await;
    }
    Ok(0)
}

pub(crate) async fn xxd(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "prul:s:c:g:i", &[]);
    if o.has('i') {
        return c.fail("-i (C include output) is not supported").await;
    }
    let plain = o.has('p');
    let upper = o.has('u');
    if o.has('r') {
        if !plain {
            return c
                .fail("-r is only supported together with -p (plain hex)")
                .await;
        }
        let src = match open_skipped(c, o.args.first(), 0).await? {
            Ok(s) => s,
            Err(m) => return c.fail(&m).await,
        };
        let mut buf = [0u8; 256];
        let mut half: Option<u8> = None;
        let mut out = Vec::new();
        loop {
            let n = src.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            out.clear();
            for &b in &buf[..n] {
                if let Some(d) = (b as char).to_digit(16) {
                    match half.take() {
                        Some(h) => out.push((h << 4) | d as u8),
                        None => half = Some(d as u8),
                    }
                }
            }
            c.out_bytes(&out).await?;
        }
        return Ok(0);
    }
    let limit = match o.val('l') {
        Some(n) => match parse_size(n) {
            Some(v) => v,
            None => return c.fail(&format!("invalid length '{n}'")).await,
        },
        None => u64::MAX,
    };
    let skip = match o.val('s') {
        Some(n) => match parse_size(n.trim_start_matches('+')) {
            Some(v) => v,
            None => return c.fail(&format!("invalid offset '{n}'")).await,
        },
        None => 0,
    };
    let cols: usize = o
        .val('c')
        .and_then(|v| v.parse().ok())
        .unwrap_or(if plain { 30 } else { 16 })
        .clamp(1, 64);
    let group: usize = o.val('g').and_then(|v| v.parse().ok()).unwrap_or(2);
    let src = match open_skipped(c, o.args.first(), skip).await? {
        Ok(s) => s,
        Err(m) => return c.fail(&m).await,
    };
    let mut off = skip;
    let mut left = limit;
    let mut block = alloc::vec![0u8; cols];
    let mut out = String::new();
    let hex = |b: u8| -> String {
        if upper {
            format!("{b:02X}")
        } else {
            format!("{b:02x}")
        }
    };
    loop {
        let want = left.min(cols as u64) as usize;
        let n = if want == 0 {
            0
        } else {
            read_block(&src, &mut block[..want]).await?
        };
        if n == 0 {
            break;
        }
        left -= n as u64;
        if plain {
            for b in &block[..n] {
                out.push_str(&hex(*b));
            }
            out.push('\n');
        } else {
            out.push_str(&format!("{off:08x}: "));
            for (i, b) in block.iter().enumerate() {
                if i < n {
                    out.push_str(&hex(*b));
                } else {
                    out.push_str("  ");
                }
                if group > 0 && (i + 1).is_multiple_of(group) {
                    out.push(' ');
                }
            }
            if group == 0 || !cols.is_multiple_of(group) {
                out.push(' ');
            }
            out.push(' ');
            for b in &block[..n] {
                out.push(if (32..127).contains(b) {
                    *b as char
                } else {
                    '.'
                });
            }
            out.push('\n');
        }
        off += n as u64;
        if out.len() > 512 {
            c.out(&out).await?;
            out.clear();
        }
    }
    c.out(&out).await?;
    if o.args.first().is_some_and(|f| f != "-") {
        let _ = src.close().await;
    }
    Ok(0)
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 of `data` (used for HTTP basic auth).
pub(crate) fn base64_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let v = (chunk[0] as u32) << 16
            | (chunk.get(1).copied().unwrap_or(0) as u32) << 8
            | chunk.get(2).copied().unwrap_or(0) as u32;
        out.push(B64[(v >> 18) as usize & 63] as char);
        out.push(B64[(v >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(v >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[v as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

pub(crate) async fn base64(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "dDiw:", &["decode", "ignore-garbage", "wrap="]);
    let decode = o.has('d') || o.has('D') || o.has_long("decode");
    let wrap: usize = match o.val('w').or(o.long_val("wrap")) {
        Some(w) => match w.parse() {
            Ok(n) => n,
            Err(_) => return c.fail(&format!("invalid wrap size: '{w}'")).await,
        },
        None => 76,
    };
    let src = match open_skipped(c, o.args.first(), 0).await? {
        Ok(s) => s,
        Err(m) => return c.fail(&m).await,
    };
    let mut buf = alloc::vec![0u8; 510];
    let mut out: Vec<u8> = Vec::with_capacity(800);
    let mut status = 0;
    if decode {
        let mut acc = 0u32;
        let mut bits = 0u32;
        let mut done = false;
        loop {
            let n = src.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            out.clear();
            for &b in &buf[..n] {
                let v = match b {
                    b'A'..=b'Z' => b - b'A',
                    b'a'..=b'z' => b - b'a' + 26,
                    b'0'..=b'9' => b - b'0' + 52,
                    b'+' | b'-' => 62,
                    b'/' | b'_' => 63,
                    b'=' => {
                        done = true;
                        continue;
                    }
                    b'\n' | b'\r' | b' ' | b'\t' => continue,
                    _ => {
                        if !o.has('i') && !o.has_long("ignore-garbage") {
                            status = 1;
                        }
                        continue;
                    }
                };
                if done {
                    continue;
                }
                acc = (acc << 6) | v as u32;
                bits += 6;
                if bits >= 8 {
                    bits -= 8;
                    out.push((acc >> bits) as u8);
                }
            }
            c.out_bytes(&out).await?;
        }
        if status != 0 {
            c.err("base64: invalid input\n").await;
        }
    } else {
        let mut col = 0usize;
        let mut carry: Vec<u8> = Vec::new();
        loop {
            let n = read_block(&src, &mut buf).await?;
            let eof = n < buf.len();
            carry.extend_from_slice(&buf[..n]);
            let usable = if eof {
                carry.len()
            } else {
                carry.len() / 3 * 3
            };
            let enc = base64_encode(&carry[..usable]);
            carry.drain(..usable);
            out.clear();
            for ch in enc.bytes() {
                out.push(ch);
                col += 1;
                if wrap > 0 && col == wrap {
                    out.push(b'\n');
                    col = 0;
                }
            }
            if eof && wrap > 0 && col > 0 {
                out.push(b'\n');
            }
            c.out_bytes(&out).await?;
            if eof {
                break;
            }
        }
    }
    if o.args.first().is_some_and(|f| f != "-") {
        let _ = src.close().await;
    }
    Ok(status)
}

pub(crate) async fn sums(c: &Cmd<'_>) -> CmdResult {
    #[cfg(feature = "extra")]
    use md5::Md5;
    use sha2::{Digest, Sha256};
    let o = opts!(c, "bctz", &["check", "binary", "text", "tag"]);
    if o.has('c') || o.has_long("check") {
        return c
            .fail("-c is not supported; compare the printed sums yourself")
            .await;
    }
    let sha = c.name() == "sha256sum";
    let inputs: Vec<String> = if o.args.is_empty() {
        alloc::vec!["-".to_string()]
    } else {
        o.args.clone()
    };
    let mut status = 0;
    let mut buf = alloc::vec![0u8; 512];
    for file in &inputs {
        let src = match c.open_input(file).await {
            Ok(s) => s,
            Err(e) => {
                c.err(&format!("{}: {file}: {e}\n", c.name())).await;
                status = 1;
                continue;
            }
        };
        if file != "-"
            && c.vfs()
                .stat(&c.path(file))
                .await
                .is_ok_and(|m| m.kind == FileType::Dir)
        {
            c.err(&format!("{}: {file}: Is a directory\n", c.name()))
                .await;
            status = 1;
            continue;
        }
        let mut h256 = Sha256::new();
        #[cfg(feature = "extra")]
        let mut h5 = Md5::new();
        let mut failed: Option<Error> = None;
        loop {
            match src.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if sha {
                        h256.update(&buf[..n]);
                    }
                    #[cfg(feature = "extra")]
                    if !sha {
                        h5.update(&buf[..n]);
                    }
                }
                Err(crate::io::IoError::Fs(e)) => {
                    failed = Some(e);
                    break;
                }
                Err(e) => return Err(e.into()),
            }
        }
        if file != "-" {
            let _ = src.close().await;
        }
        if let Some(e) = failed {
            c.err(&format!("{}: {file}: {e}\n", c.name())).await;
            status = 1;
            continue;
        }
        let mut line = String::new();
        if sha {
            for b in h256.finalize().iter() {
                line.push_str(&format!("{b:02x}"));
            }
        }
        #[cfg(feature = "extra")]
        if !sha {
            for b in h5.finalize().iter() {
                line.push_str(&format!("{b:02x}"));
            }
        }
        line.push_str(&format!("  {file}\n"));
        c.out(&line).await?;
    }
    Ok(status)
}
