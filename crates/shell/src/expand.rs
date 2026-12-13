//! Word expansion: brace expansion, tilde, parameters, command
//! substitution, arithmetic, field splitting and pathname expansion.

use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use vfs::OpenFlags;

use super::arith::{self, ArithEnv};
use super::ast::*;
use super::glob;
use super::interp::{Ctl, Interp, LocalFut, Res};
use super::io::{Io, Stream};

/// An expansion error; `fatal` ones end the script (like `${x:?}`).
pub(crate) struct ExpErr {
    pub msg: String,
    pub fatal: bool,
    /// An arithmetic error: ends the command line like in bash.
    pub arith: bool,
}

fn soft(msg: String) -> ExpErr {
    ExpErr {
        msg,
        fatal: false,
        arith: false,
    }
}

fn arith_err(msg: String) -> ExpErr {
    ExpErr {
        msg,
        fatal: false,
        arith: true,
    }
}

#[derive(Default)]
struct Field {
    /// The field's text after quote removal.
    text: String,
    /// The same as a glob pattern: quoted characters are escaped.
    pat: String,
    /// An unquoted glob metacharacter was seen.
    glob: bool,
    /// The field exists even if empty (it had quotes or text).
    any: bool,
}

struct Out {
    fields: Vec<Field>,
    cur: Field,
    /// Field splitting is active (command words); otherwise everything
    /// lands in one field.
    split: bool,
    /// Bytes the expansion may still produce; `overflow` once exceeded.
    budget: usize,
    overflow: bool,
    /// Skip building the glob pattern (plain string expansion).
    no_pat: bool,
}

impl Out {
    fn new(split: bool, budget: usize) -> Out {
        Out {
            fields: Vec::new(),
            cur: Field::default(),
            split,
            budget,
            overflow: false,
            no_pat: false,
        }
    }

    /// Account for `n` more bytes; false (and `overflow`) when over budget.
    fn spend(&mut self, n: usize) -> bool {
        if n > self.budget {
            self.overflow = true;
            self.budget = 0;
            false
        } else {
            self.budget -= n;
            true
        }
    }

    fn push_quoted(&mut self, s: &str) {
        if !self.spend(s.len()) {
            return;
        }
        self.cur.text.push_str(s);
        if !self.no_pat {
            glob::escape_into(&mut self.cur.pat, s);
        }
        self.cur.any = true;
    }

    fn push_lit(&mut self, s: &str) {
        if s.is_empty() || !self.spend(s.len()) {
            return;
        }
        self.cur.text.push_str(s);
        if !self.no_pat {
            self.cur.pat.push_str(s);
        }
        self.cur.glob |= s.contains(['*', '?', '[']);
        self.cur.any = true;
    }

    fn end_field(&mut self) {
        if self.cur.any {
            self.fields.push(core::mem::take(&mut self.cur));
        } else {
            self.cur = Field::default();
        }
    }

    /// Append the result of an unquoted expansion, splitting at IFS.
    fn push_expansion(&mut self, s: &str, ifs: &str) {
        if !self.split {
            self.push_lit(s);
            return;
        }
        let is_ws = |c: char| ifs.contains(c) && (c == ' ' || c == '\t' || c == '\n');
        let is_delim = |c: char| ifs.contains(c);
        let mut chars = s.chars().peekable();
        let mut buf = [0u8; 4];
        while let Some(c) = chars.next() {
            if !is_delim(c) {
                self.push_lit(c.encode_utf8(&mut buf));
                continue;
            }
            if is_ws(c) {
                // A run of IFS whitespace, optionally around one other delimiter.
                while chars.peek().is_some_and(|n| is_ws(*n)) {
                    chars.next();
                }
                if chars.peek().is_some_and(|n| is_delim(*n) && !is_ws(*n)) {
                    chars.next();
                    self.cur.any = true;
                    while chars.peek().is_some_and(|n| is_ws(*n)) {
                        chars.next();
                    }
                }
                self.end_field();
            } else {
                self.cur.any = true;
                self.end_field();
                while chars.peek().is_some_and(|n| is_ws(*n)) {
                    chars.next();
                }
            }
        }
    }
}

struct VarEnv<'a>(&'a Interp);

impl ArithEnv for VarEnv<'_> {
    fn get(&self, name: &str) -> Option<String> {
        self.0.var(name)
    }
    fn set(&mut self, name: &str, value: i64) {
        self.0.assign(name, value.to_string());
    }
}

/// One element of a word during brace expansion: a literal character or
/// (by index) one of the word's non-literal parts.
#[derive(Clone, Copy)]
enum Atom {
    Ch(char),
    Part(u32),
}

/// Most words produced by one brace expansion, and the widest `{a..b}` range.
const BRACE_MAX: usize = 1024;

/// `{a..b}` / `{a..b..step}` over integers or single letters.
fn brace_range(inner: &[Atom]) -> Option<Vec<String>> {
    let mut s = String::new();
    for a in inner {
        match a {
            Atom::Ch(c) => s.push(*c),
            Atom::Part(_) => return None,
        }
    }
    let mut it = s.split("..");
    let (a, b) = (it.next()?, it.next()?);
    let step = it.next();
    if it.next().is_some() {
        return None;
    }
    let step: i64 = match step {
        Some(t) => t.parse::<i64>().ok()?.abs().max(1),
        None => 1,
    };
    let mut out = Vec::new();
    if let (Ok(x), Ok(y)) = (a.parse::<i64>(), b.parse::<i64>()) {
        if (x.checked_sub(y)?.checked_abs()? / step) as usize >= BRACE_MAX {
            return None;
        }
        let width = if (a.starts_with('0') && a.len() > 1) || (b.starts_with('0') && b.len() > 1) {
            a.len().max(b.len())
        } else {
            0
        };
        let mut v = x;
        loop {
            out.push(format!("{v:0width$}"));
            if x <= y {
                v += step;
                if v > y {
                    break;
                }
            } else {
                v -= step;
                if v < y {
                    break;
                }
            }
        }
        return Some(out);
    }
    let (mut ca, mut cb) = (a.chars(), b.chars());
    if let (Some(x), None, Some(y), None) = (ca.next(), ca.next(), cb.next(), cb.next()) {
        if x.is_ascii_alphabetic() && y.is_ascii_alphabetic() {
            let (x, y) = (x as i64, y as i64);
            let mut v = x;
            loop {
                out.push(((v as u8) as char).to_string());
                if x <= y {
                    v += step;
                    if v > y {
                        break;
                    }
                } else {
                    v -= step;
                    if v < y {
                        break;
                    }
                }
            }
            return Some(out);
        }
    }
    None
}

fn brace_expand_atoms(atoms: Vec<Atom>, out: &mut Vec<Vec<Atom>>, budget: &mut usize, depth: u32) {
    let mut i = 0;
    // Beyond a few groups per word the rest stays literal (bounds recursion).
    while i < atoms.len() && depth < 12 {
        if !matches!(atoms[i], Atom::Ch('{')) {
            i += 1;
            continue;
        }
        // Find the matching close brace and the top-level commas.
        let mut nest = 0;
        let mut commas = Vec::new();
        let mut close = None;
        for (j, a) in atoms.iter().enumerate().skip(i + 1) {
            match a {
                Atom::Ch('{') => nest += 1,
                Atom::Ch('}') => {
                    if nest == 0 {
                        close = Some(j);
                        break;
                    }
                    nest -= 1;
                }
                Atom::Ch(',') if nest == 0 => commas.push(j),
                _ => {}
            }
        }
        let close = match close {
            Some(c) => c,
            None => {
                i += 1;
                continue;
            }
        };
        let alts: Vec<Vec<Atom>> = if !commas.is_empty() {
            let mut v = Vec::new();
            let mut start = i + 1;
            for &c in commas.iter().chain(core::iter::once(&close)) {
                v.push(atoms[start..c].to_vec());
                start = c + 1;
            }
            v
        } else if let Some(range) = brace_range(&atoms[i + 1..close]) {
            range
                .into_iter()
                .map(|s| s.chars().map(Atom::Ch).collect())
                .collect()
        } else {
            i += 1;
            continue;
        };
        for alt in alts {
            if *budget == 0 {
                return;
            }
            let mut next = atoms[..i].to_vec();
            next.extend(alt);
            next.extend_from_slice(&atoms[close + 1..]);
            brace_expand_atoms(next, out, budget, depth + 1);
        }
        return;
    }
    if *budget > 0 {
        *budget -= 1;
        out.push(atoms);
    }
}

/// Result of a brace expansion.
enum Braced {
    /// The word was purely literal: the resulting strings.
    Lits(Vec<String>),
    Words(Vec<Word>),
}

/// Brace expansion of one word (`a{b,c}d`, `{1..5}`); `None` if the word
/// has no brace group. Part of the `extra` tier of the shell: without the
/// feature `extra` braces are ordinary characters (as in a POSIX `sh`).
fn brace_expand(word: &Word) -> Option<Braced> {
    if !cfg!(feature = "extra") {
        return None;
    }
    let has = word
        .parts
        .iter()
        .any(|p| matches!(p, WordPart::Lit(s) if s.contains('{')));
    if !has {
        return None;
    }
    let mut atoms = Vec::new();
    let mut all_lit = true;
    for (i, p) in word.parts.iter().enumerate() {
        match p {
            WordPart::Lit(s) => atoms.extend(s.chars().map(Atom::Ch)),
            _ => {
                all_lit = false;
                atoms.push(Atom::Part(i as u32));
            }
        }
    }
    let mut out = Vec::new();
    let mut budget = BRACE_MAX;
    brace_expand_atoms(atoms, &mut out, &mut budget, 0);
    if out.len() <= 1 {
        return None;
    }
    if all_lit {
        return Some(Braced::Lits(
            out.iter()
                .map(|atoms| {
                    atoms
                        .iter()
                        .filter_map(|a| match a {
                            Atom::Ch(c) => Some(*c),
                            Atom::Part(_) => None,
                        })
                        .collect()
                })
                .collect(),
        ));
    }
    let words = out
        .iter()
        .map(|atoms| {
            let mut parts: Vec<WordPart> = Vec::new();
            for a in atoms {
                match a {
                    Atom::Ch(c) => {
                        if let Some(WordPart::Lit(s)) = parts.last_mut() {
                            s.push(*c);
                        } else {
                            parts.push(WordPart::Lit(c.to_string()));
                        }
                    }
                    Atom::Part(i) => parts.push(word.parts[*i as usize].clone()),
                }
            }
            Word { parts }
        })
        .collect();
    Some(Braced::Words(words))
}

impl Interp {
    fn ifs(&self) -> String {
        self.var("IFS").unwrap_or_else(|| " \t\n".to_string())
    }

    /// Report a failed expansion; the command does not run.
    pub(crate) async fn expansion_failed(&self, io: &Io, e: ExpErr) -> Res {
        self.errmsg(io, &e.msg).await;
        // bash ends a non-interactive shell here (`${x:?}`, unset variables
        // under `set -u`, arithmetic errors). The top-level shell then
        // reports 127 for the first two, a subshell 1.
        self.set_status(1);
        if e.fatal {
            self.st.borrow_mut().expansion_abort = true;
        }
        if e.fatal || e.arith {
            Err(Ctl::Exit(1))
        } else {
            Ok(1)
        }
    }

    /// Evaluate an arithmetic expression against the shell variables.
    pub(crate) fn arith(&self, text: &str) -> Result<i64, String> {
        let mut env = VarEnv(self);
        arith::eval(text, &mut env)
    }

    /// Full expansion of command words into arguments.
    pub(crate) async fn expand_words(
        &self,
        words: &[Word],
        io: &Io,
    ) -> Result<Vec<String>, ExpErr> {
        let mut argv = Vec::new();
        // `export A=$B`, `local x=$y`: assignment arguments of declaration
        // commands are not split or globbed.
        let decl = matches!(
            words.first().and_then(|w| w.as_plain()),
            Some("export" | "local" | "declare" | "typeset" | "readonly")
        );
        for w in words {
            if decl {
                if let Some(WordPart::Lit(first)) = w.parts.first() {
                    if first
                        .split_once('=')
                        .is_some_and(|(n, _)| super::parse::is_name(n))
                    {
                        argv.push(self.expand_str(w, io).await?);
                        continue;
                    }
                }
            }
            match brace_expand(w) {
                Some(Braced::Lits(list)) => {
                    for text in list {
                        if text.contains(['*', '?', '[']) {
                            self.expand_word_fields(&Word::lit(&text), io, &mut argv)
                                .await?;
                        } else {
                            argv.push(text);
                        }
                    }
                }
                Some(Braced::Words(list)) => {
                    for bw in &list {
                        self.expand_word_fields(bw, io, &mut argv).await?;
                    }
                }
                None => self.expand_word_fields(w, io, &mut argv).await?,
            }
        }
        Ok(argv)
    }

    async fn expand_word_fields(
        &self,
        w: &Word,
        io: &Io,
        argv: &mut Vec<String>,
    ) -> Result<(), ExpErr> {
        // Fast path: a plain literal without glob characters.
        if let [WordPart::Lit(s)] = w.parts.as_slice() {
            if !s.contains(['*', '?', '[']) {
                argv.push(s.clone());
                return Ok(());
            }
        }
        let mut out = Out::new(true, self.core.limits.var_max);
        self.expand_parts(&w.parts, io, &mut out, false).await?;
        self.check_overflow(&out)?;
        out.end_field();
        for f in out.fields {
            if f.glob {
                let matches = self.glob_paths(&f.pat).await;
                if matches.is_empty() {
                    argv.push(f.text);
                } else {
                    argv.extend(matches);
                }
            } else {
                argv.push(f.text);
            }
        }
        Ok(())
    }

    /// Expansion without field splitting or globbing (assignments,
    /// redirection targets, `case` subjects, here-documents).
    pub(crate) async fn expand_str(&self, w: &Word, io: &Io) -> Result<String, ExpErr> {
        if let [WordPart::Lit(s)] = w.parts.as_slice() {
            return Ok(s.clone());
        }
        let mut out = Out::new(false, self.core.limits.var_max);
        out.no_pat = true;
        self.expand_parts(&w.parts, io, &mut out, false).await?;
        self.check_overflow(&out)?;
        Ok(out.cur.text)
    }

    /// Expansion into a glob pattern: quoted parts match literally.
    pub(crate) async fn expand_pattern(&self, w: &Word, io: &Io) -> Result<String, ExpErr> {
        let mut out = Out::new(false, self.core.limits.var_max);
        self.expand_parts(&w.parts, io, &mut out, false).await?;
        self.check_overflow(&out)?;
        Ok(out.cur.pat)
    }

    fn check_overflow(&self, out: &Out) -> Result<(), ExpErr> {
        if out.overflow {
            Err(soft(format!(
                "word expansion exceeds {} bytes; use a file or a pipe",
                self.core.limits.var_max
            )))
        } else {
            Ok(())
        }
    }

    fn expand_parts<'a>(
        &'a self,
        parts: &'a [WordPart],
        io: &'a Io,
        out: &'a mut Out,
        quoted: bool,
    ) -> LocalFut<'a, Result<(), ExpErr>> {
        Box::pin(async move {
            for p in parts {
                match p {
                    WordPart::Lit(s) => {
                        if quoted {
                            out.push_quoted(s);
                        } else {
                            out.push_lit(s);
                        }
                    }
                    WordPart::Quoted(s) => out.push_quoted(s),
                    WordPart::Tilde => {
                        let home = self.var("HOME").unwrap_or_else(|| "/".to_string());
                        out.push_quoted(&home);
                    }
                    WordPart::DQuoted(inner) => {
                        // "$@" with no arguments produces no field at all.
                        let only_at = matches!(inner.as_slice(),
                            [WordPart::Param(Param { name, op: ParamOp::Plain })] if name == "@");
                        if !(only_at && self.st.borrow().args.is_empty()) {
                            out.cur.any = true;
                        }
                        self.expand_parts(inner, io, out, true).await?;
                    }
                    WordPart::Param(param) => self.expand_param(param, io, out, quoted).await?,
                    WordPart::Cmd(script) => {
                        let s = self.cmd_subst(script, io).await?;
                        if quoted {
                            out.push_quoted(&s);
                        } else {
                            out.push_expansion(&s, &self.ifs());
                        }
                    }
                    WordPart::Arith(inner) => {
                        let mut tmp = Out::new(false, 4096);
                        self.expand_parts(inner, io, &mut tmp, true).await?;
                        let v = self.arith(&tmp.cur.text).map_err(arith_err)?;
                        out.push_quoted(&v.to_string());
                    }
                }
            }
            Ok(())
        })
    }

    /// Expand the word of `${x:-word}` / `${x:+word}` in place. Outside
    /// double quotes its literal text is split into fields like any
    /// unquoted expansion result.
    async fn expand_inner_word(
        &self,
        word: &Word,
        io: &Io,
        out: &mut Out,
        quoted: bool,
    ) -> Result<(), ExpErr> {
        if quoted || !out.split {
            return self.expand_parts(&word.parts, io, out, quoted).await;
        }
        let ifs = self.ifs();
        for part in &word.parts {
            match part {
                WordPart::Lit(s) => out.push_expansion(s, &ifs),
                other => {
                    self.expand_parts(core::slice::from_ref(other), io, out, false)
                        .await?
                }
            }
        }
        Ok(())
    }

    /// The raw value of a parameter: `Ok(None)` when unset.
    fn param_raw(&self, name: &str) -> Option<String> {
        let st = self.st.borrow();
        match name {
            "?" => Some(st.status.to_string()),
            "#" => Some(st.args.len().to_string()),
            "$" => Some("1".to_string()),
            "!" => {
                if st.last_bg == 0 {
                    None
                } else {
                    Some(st.last_bg.to_string())
                }
            }
            "0" => Some(st.arg0.clone()),
            "-" => {
                let mut f = String::new();
                if st.errexit {
                    f.push('e');
                }
                if st.nounset {
                    f.push('u');
                }
                if st.xtrace {
                    f.push('x');
                }
                Some(f)
            }
            "@" | "*" => {
                if st.args.is_empty() {
                    None
                } else {
                    Some(st.args.join(" "))
                }
            }
            "RANDOM" => {
                drop(st);
                let mut st = self.st.borrow_mut();
                let mut x = st.rng;
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                st.rng = x;
                Some(((x >> 8) & 0x7fff).to_string())
            }
            "SECONDS" => Some(
                embassy_time::Instant::now()
                    .duration_since(self.core.boot)
                    .as_secs()
                    .to_string(),
            ),
            n if n.as_bytes()[0].is_ascii_digit() => {
                let i: usize = n.parse().unwrap_or(usize::MAX);
                st.args.get(i.wrapping_sub(1)).cloned()
            }
            n => st.get(n).map(|s| s.to_string()),
        }
    }

    async fn expand_param(
        &self,
        p: &Param,
        io: &Io,
        out: &mut Out,
        quoted: bool,
    ) -> Result<(), ExpErr> {
        let name = p.name.as_str();
        let is_list = name == "@" || name == "*";
        if is_list && matches!(p.op, ParamOp::Plain) {
            let args = self.st.borrow().args.clone();
            let ifs = self.ifs();
            if quoted && name == "@" && out.split {
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        out.cur.any = true;
                        out.end_field();
                    }
                    out.push_quoted(a);
                }
            } else if quoted {
                let sep = if name == "*" {
                    ifs.chars()
                        .next()
                        .map(|c| c.to_string())
                        .unwrap_or_default()
                } else {
                    " ".to_string()
                };
                out.push_quoted(&args.join(&sep));
            } else {
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        if out.split {
                            out.end_field();
                        } else {
                            out.push_lit(" ");
                        }
                    }
                    out.push_expansion(a, &ifs);
                }
            }
            return Ok(());
        }
        let raw = self.param_raw(name);
        let value: Option<String> = match &p.op {
            ParamOp::Plain => {
                if raw.is_none() && self.st.borrow().nounset && !is_list {
                    return Err(ExpErr {
                        msg: format!("{name}: unbound variable"),
                        fatal: true,
                        arith: false,
                    });
                }
                raw
            }
            ParamOp::Length => Some(if is_list {
                self.st.borrow().args.len().to_string()
            } else {
                raw.map_or(0, |v| v.chars().count()).to_string()
            }),
            ParamOp::Default { colon, word } | ParamOp::Assign { colon, word } => {
                let missing = match &raw {
                    None => true,
                    Some(v) => *colon && v.is_empty(),
                };
                if !missing {
                    raw
                } else if matches!(p.op, ParamOp::Assign { .. }) {
                    let v = self.expand_str(word, io).await?;
                    if !super::parse::is_name(name) {
                        return Err(soft(format!("${name}: cannot assign in this way")));
                    }
                    self.assign(name, v.clone());
                    Some(v)
                } else {
                    // The default word is expanded in place, keeping its own quoting.
                    return self.expand_inner_word(word, io, out, quoted).await;
                }
            }
            ParamOp::Alt { colon, word } => {
                let present = match &raw {
                    None => false,
                    Some(v) => !(*colon && v.is_empty()),
                };
                if present {
                    return self.expand_inner_word(word, io, out, quoted).await;
                }
                None
            }
            ParamOp::Error { colon, word } => {
                let missing = match &raw {
                    None => true,
                    Some(v) => *colon && v.is_empty(),
                };
                if missing {
                    let mut msg = self.expand_str(word, io).await?;
                    if msg.is_empty() {
                        msg = "parameter null or not set".to_string();
                    }
                    return Err(ExpErr {
                        msg: format!("{name}: {msg}"),
                        fatal: true,
                        arith: false,
                    });
                }
                raw
            }
            ParamOp::TrimPrefix { longest, pat } => {
                let pat = self.expand_pattern(pat, io).await?;
                raw.map(|v| match glob::match_prefix(&pat, &v, *longest) {
                    Some(n) => v[n..].to_string(),
                    None => v,
                })
            }
            ParamOp::TrimSuffix { longest, pat } => {
                let pat = self.expand_pattern(pat, io).await?;
                raw.map(|v| match glob::match_suffix(&pat, &v, *longest) {
                    Some(n) => v[..n].to_string(),
                    None => v,
                })
            }
            ParamOp::Replace { all, pat, rep } => {
                let mut pat = self.expand_pattern(pat, io).await?;
                let rep = self.expand_str(rep, io).await?;
                // ${v/#pat/rep} and ${v/%pat/rep} anchor at the start / end.
                let anchor = match pat.as_bytes().first() {
                    Some(b'#') => Some(true),
                    Some(b'%') => Some(false),
                    _ => None,
                };
                if anchor.is_some() {
                    pat.remove(0);
                }
                raw.map(|v| replace_pattern(&v, &pat, &rep, *all, anchor))
            }
            ParamOp::Substr { offset, length } => {
                let off = self.arith(offset).map_err(soft)?;
                let len = match length {
                    Some(l) => Some(self.arith(l).map_err(soft)?),
                    None => None,
                };
                raw.map(|v| {
                    let chars: Vec<char> = v.chars().collect();
                    let n = chars.len() as i64;
                    let start = if off < 0 {
                        (n + off).max(0)
                    } else {
                        off.min(n)
                    };
                    let end = match len {
                        None => n,
                        Some(l) if l < 0 => (n + l).max(start),
                        Some(l) => (start + l).min(n),
                    };
                    chars[start as usize..end as usize].iter().collect()
                })
            }
            ParamOp::Case { upper, all } => raw.map(|v| {
                let conv = |c: char| -> String {
                    if *upper {
                        c.to_uppercase().collect()
                    } else {
                        c.to_lowercase().collect()
                    }
                };
                if *all {
                    v.chars().map(conv).collect()
                } else {
                    let mut it = v.chars();
                    match it.next() {
                        Some(f) => conv(f) + it.as_str(),
                        None => String::new(),
                    }
                }
            }),
        };
        if let Some(v) = value {
            if quoted {
                out.push_quoted(&v);
            } else {
                out.push_expansion(&v, &self.ifs());
            }
        }
        Ok(())
    }

    /// Run a command substitution and return its output without trailing newlines.
    async fn cmd_subst(&self, script: &Rc<Script>, io: &Io) -> Result<String, ExpErr> {
        // `$(< file)`: read the file directly.
        if let [item] = script.items.as_slice() {
            if let ([cmd], true) = (item.list.first.cmds.as_slice(), item.list.rest.is_empty()) {
                if let (CmdKind::Simple { assigns, words }, [r]) =
                    (&cmd.kind, cmd.redirs.as_slice())
                {
                    if assigns.is_empty() && words.is_empty() && r.kind == RedirKind::In {
                        let target = self.expand_str(&r.target, io).await?;
                        let limit = self.core.limits.capture_max;
                        let f = self
                            .vfs()
                            .open(&self.path(&target), OpenFlags::READ)
                            .await
                            .map_err(|e| soft(format!("{target}: {e}")))?;
                        let mut data = Vec::new();
                        let mut buf = [0u8; 256];
                        loop {
                            let n = f
                                .read(&mut buf)
                                .await
                                .map_err(|e| soft(format!("{target}: {e}")))?;
                            if n == 0 {
                                break;
                            }
                            if data.len() + n > limit {
                                return Err(soft(format!(
                                    "command substitution: output exceeds {limit} bytes"
                                )));
                            }
                            data.extend_from_slice(&buf[..n]);
                        }
                        let _ = f.close().await;
                        return Ok(finish_capture(data));
                    }
                }
            }
        }
        let limit = self.core.limits.capture_max;
        let (stdout, cap) = Stream::capture(limit);
        let sub = self.subshell();
        let sio = Io {
            stdin: io.stdin.clone(),
            stdout,
            stderr: io.stderr.clone(),
        };
        let status = sub.run_toplevel(script, &sio).await;
        drop(sio);
        {
            let mut st = self.st.borrow_mut();
            st.status = status;
            st.status_of_subst = Some(status);
        }
        if cap.overflow.get() {
            return Err(soft(format!(
                "command substitution: output exceeds {limit} bytes"
            )));
        }
        let data = core::mem::take(&mut *cap.data.borrow_mut());
        Ok(finish_capture(data))
    }

    /// Pathname expansion of a glob pattern, sorted; empty if nothing matches.
    pub(crate) async fn glob_paths(&self, pattern: &str) -> Vec<String> {
        let limit = self.core.limits.glob_max;
        let absolute = pattern.starts_with('/');
        let trailing = pattern.ends_with('/');
        let segs: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
        let mut cur: Vec<String> = alloc::vec![if absolute {
            "/".to_string()
        } else {
            String::new()
        }];
        let join = |base: &str, name: &str| -> String {
            if base.is_empty() {
                name.to_string()
            } else if base.ends_with('/') {
                format!("{base}{name}")
            } else {
                format!("{base}/{name}")
            }
        };
        let mut last_literal = false;
        for (i, seg) in segs.iter().enumerate() {
            let last = i + 1 == segs.len();
            let mut next = Vec::new();
            if !glob::has_glob(seg) {
                let lit = glob::unescape(seg);
                for base in &cur {
                    next.push(join(base, &lit));
                }
                last_literal = true;
            } else {
                last_literal = false;
                for base in &cur {
                    let dir = self.path(if base.is_empty() { "." } else { base });
                    let mut d = match self.vfs().read_dir(&dir).await {
                        Ok(d) => d,
                        Err(_) => continue,
                    };
                    let mut names = Vec::new();
                    while let Ok(Some(e)) = d.next().await {
                        if e.name.starts_with('.') && !seg.starts_with('.') {
                            continue;
                        }
                        if (!last || trailing) && !e.meta.is_dir() {
                            continue;
                        }
                        if glob::glob_match(seg, &e.name) {
                            names.push(e.name);
                            if names.len() + next.len() >= limit {
                                break;
                            }
                        }
                    }
                    names.sort();
                    for n in names {
                        next.push(join(base, &n));
                    }
                }
            }
            cur = next;
            if cur.is_empty() {
                return cur;
            }
        }
        if last_literal {
            let mut kept = Vec::new();
            for c in cur {
                if self.vfs().exists(&self.path(&c)).await {
                    kept.push(c);
                }
            }
            cur = kept;
        }
        if trailing {
            for c in cur.iter_mut() {
                if !c.ends_with('/') {
                    c.push('/');
                }
            }
        }
        cur
    }
}

fn finish_capture(mut data: Vec<u8>) -> String {
    while data.last() == Some(&b'\n') {
        data.pop();
    }
    match String::from_utf8(data) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

/// `${v/pat/rep}`: replace the first (or every) longest match of a glob pattern.
fn replace_pattern(v: &str, pat: &str, rep: &str, all: bool, anchor: Option<bool>) -> String {
    match anchor {
        Some(true) => {
            return match glob::match_prefix(pat, v, true) {
                Some(n) => format!("{rep}{}", &v[n..]),
                None => v.to_string(),
            };
        }
        Some(false) => {
            return match glob::match_suffix(pat, v, true) {
                Some(n) => format!("{}{rep}", &v[..n]),
                None => v.to_string(),
            };
        }
        None => {}
    }
    if pat.is_empty() {
        return v.to_string();
    }
    let mut out = String::new();
    let mut i = 0;
    let mut done = false;
    while i < v.len() {
        if !done {
            if let Some(n) = glob::match_prefix(pat, &v[i..], true) {
                if n > 0 {
                    out.push_str(rep);
                    i += n;
                    done = !all;
                    continue;
                }
            }
        }
        let c = v[i..].chars().next().unwrap_or(' ');
        out.push(c);
        i += c.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "extra")]
    fn braces(src: &str) -> Vec<String> {
        let w = Word::lit(src);
        match brace_expand(&w) {
            Some(Braced::Lits(v)) => v,
            Some(Braced::Words(_)) => panic!("literal word"),
            None => alloc::vec![src.to_string()],
        }
    }

    #[test]
    #[cfg(feature = "extra")]
    fn brace_expansion() {
        assert_eq!(braces("a{b,c}d"), ["abd", "acd"]);
        assert_eq!(braces("{a,b}{1,2}"), ["a1", "a2", "b1", "b2"]);
        assert_eq!(braces("x{a,{b,c}}y"), ["xay", "xby", "xcy"]);
        assert_eq!(braces("{1..4}"), ["1", "2", "3", "4"]);
        assert_eq!(braces("{3..1}"), ["3", "2", "1"]);
        assert_eq!(braces("{01..03}"), ["01", "02", "03"]);
        assert_eq!(braces("{1..10..3}"), ["1", "4", "7", "10"]);
        assert_eq!(braces("{a..d}"), ["a", "b", "c", "d"]);
        assert_eq!(braces("{a}"), ["{a}"]);
        assert_eq!(braces("{}"), ["{}"]);
        assert_eq!(braces("a{b"), ["a{b"]);
        assert_eq!(braces("{a,b"), ["{a,b"]);
        assert_eq!(braces("{,x}"), ["", "x"]);
        assert_eq!(braces("{a,b}}"), ["a}", "b}"]);
        assert_eq!(braces("{1..100000000}"), ["{1..100000000}"]);
    }

    #[test]
    fn splitting() {
        let mut o = Out::new(true, usize::MAX);
        o.push_expansion("  a  b c ", " \t\n");
        o.end_field();
        let f: Vec<&str> = o.fields.iter().map(|f| f.text.as_str()).collect();
        assert_eq!(f, ["a", "b", "c"]);

        let mut o = Out::new(true, usize::MAX);
        o.push_lit("x");
        o.push_expansion("a b", " ");
        o.push_lit("y");
        o.end_field();
        let f: Vec<&str> = o.fields.iter().map(|f| f.text.as_str()).collect();
        assert_eq!(f, ["xa", "by"]);

        let mut o = Out::new(true, usize::MAX);
        o.push_expansion("a,,b, c ,", ", ");
        o.end_field();
        let f: Vec<&str> = o.fields.iter().map(|f| f.text.as_str()).collect();
        assert_eq!(f, ["a", "", "b", "c"]);

        let mut o = Out::new(true, usize::MAX);
        o.push_expansion("", " ");
        o.end_field();
        assert!(o.fields.is_empty());
        let mut o = Out::new(true, usize::MAX);
        o.push_quoted("");
        o.end_field();
        assert_eq!(o.fields.len(), 1);
    }

    #[test]
    fn replace() {
        assert_eq!(
            replace_pattern("hello world", "o", "0", false, None),
            "hell0 world"
        );
        assert_eq!(
            replace_pattern("hello world", "o", "0", true, None),
            "hell0 w0rld"
        );
        assert_eq!(replace_pattern("a.b.c", ".", "", true, None), "abc");
        assert_eq!(replace_pattern("aaa", "a*", "x", false, None), "x");
        assert_eq!(
            replace_pattern("file.txt", "*.", "", false, Some(true)),
            "txt"
        );
        assert_eq!(
            replace_pattern("file.txt", ".txt", ".md", false, Some(false)),
            "file.md"
        );
    }
}
