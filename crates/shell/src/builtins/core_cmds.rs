//! Shell-internal builtins: state (`cd`, `export`, `set`), control flow,
//! scripts (`eval`, `source`, `sh`), jobs, and small utilities.
// Without the `extra` tier some commands of this file are not in the command table.
#![cfg_attr(not(feature = "extra"), allow(dead_code))]

use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use embassy_time::{Duration, Instant, Timer};
use vfs::{path, FileType, OpenFlags};

use super::{getopt, opts, Cmd, CmdResult, Stop, HELP};
use crate::interp::{Ctl, Interp, JobState, Var};
use crate::io::{Io, Stream};
use crate::parse::is_name;

pub(crate) async fn cd(c: &Cmd<'_>) -> CmdResult {
    let args: Vec<&String> = c.args[1..]
        .iter()
        .filter(|a| !matches!(a.as_str(), "-L" | "-P" | "--"))
        .collect();
    if args.len() > 1 {
        c.err("sh: cd: too many arguments\n").await;
        return Ok(1);
    }
    let mut print = false;
    let target = match args.first().map(|s| s.as_str()) {
        None => c.sh.var("HOME").unwrap_or_else(|| "/".to_string()),
        Some("-") => match c.sh.var("OLDPWD") {
            Some(p) => {
                print = true;
                p
            }
            None => {
                c.err("sh: cd: OLDPWD not set\n").await;
                return Ok(1);
            }
        },
        Some(p) => p.to_string(),
    };
    let abs = c.path(&target);
    match c.vfs().stat(&abs).await {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            c.err(&format!("sh: cd: {target}: Not a directory\n")).await;
            return Ok(1);
        }
        Err(e) => {
            c.err(&format!("sh: cd: {target}: {e}\n")).await;
            return Ok(1);
        }
    }
    {
        let mut st = c.sh.st.borrow_mut();
        let old = core::mem::replace(&mut st.cwd, abs.clone());
        st.set("OLDPWD", old);
        st.set("PWD", abs.clone());
    }
    if print {
        c.out(&format!("{abs}\n")).await?;
    }
    Ok(0)
}

pub(crate) async fn pwd(c: &Cmd<'_>) -> CmdResult {
    c.out(&format!("{}\n", c.sh.cwd())).await?;
    Ok(0)
}

/// Decode backslash escapes of `echo -e` / `printf %b`. Returns `false`
/// when `\c` asked to stop all output.
fn unescape_echo(s: &str, out: &mut Vec<u8>) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' || i + 1 >= b.len() {
            out.push(b[i]);
            i += 1;
            continue;
        }
        i += 1;
        let e = b[i];
        i += 1;
        match e {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'a' => out.push(7),
            b'b' => out.push(8),
            b'e' | b'E' => out.push(27),
            b'f' => out.push(12),
            b'v' => out.push(11),
            b'\\' => out.push(b'\\'),
            b'c' => return false,
            b'0' => {
                let mut v = 0u32;
                let mut n = 0;
                while n < 3 && i < b.len() && (b'0'..=b'7').contains(&b[i]) {
                    v = v * 8 + (b[i] - b'0') as u32;
                    i += 1;
                    n += 1;
                }
                out.push(v as u8);
            }
            b'x' => {
                let mut v = 0u32;
                let mut n = 0;
                while n < 2 && i < b.len() && b[i].is_ascii_hexdigit() {
                    v = v * 16 + (b[i] as char).to_digit(16).unwrap_or(0);
                    i += 1;
                    n += 1;
                }
                if n == 0 {
                    out.extend_from_slice(b"\\x");
                } else {
                    out.push(v as u8);
                }
            }
            other => {
                out.push(b'\\');
                out.push(other);
            }
        }
    }
    true
}

pub(crate) async fn echo(c: &Cmd<'_>) -> CmdResult {
    let mut newline = true;
    let mut escapes = false;
    let mut i = 1;
    while i < c.args.len() {
        let a = c.args[i].as_bytes();
        if a.len() < 2 || a[0] != b'-' || !a[1..].iter().all(|f| matches!(f, b'n' | b'e' | b'E')) {
            break;
        }
        for f in &a[1..] {
            match f {
                b'n' => newline = false,
                b'e' => escapes = true,
                _ => escapes = false,
            }
        }
        i += 1;
    }
    let mut out = Vec::new();
    for (k, a) in c.args[i..].iter().enumerate() {
        if k > 0 {
            out.push(b' ');
        }
        if escapes {
            if !unescape_echo(a, &mut out) {
                newline = false;
                break;
            }
        } else {
            out.extend_from_slice(a.as_bytes());
        }
    }
    if newline {
        out.push(b'\n');
    }
    c.out_bytes(&out).await?;
    Ok(0)
}

fn c_number(s: &str) -> Option<i64> {
    let t = s.trim();
    if let Some(ch) = t.strip_prefix('\'').or_else(|| t.strip_prefix('"')) {
        return ch.chars().next().map(|c| c as i64);
    }
    crate::arith::parse_number(t)
}

fn pad(out: &mut Vec<u8>, s: &str, width: usize, left: bool, zero: bool) {
    let len = s.chars().count();
    if len >= width {
        out.extend_from_slice(s.as_bytes());
    } else if left {
        out.extend_from_slice(s.as_bytes());
        out.resize(out.len() + width - len, b' ');
    } else if zero {
        let (sign, digits) = match s.as_bytes().first() {
            Some(b'-') | Some(b'+') => s.split_at(1),
            _ => ("", s),
        };
        out.extend_from_slice(sign.as_bytes());
        out.resize(out.len() + width - len, b'0');
        out.extend_from_slice(digits.as_bytes());
    } else {
        out.resize(out.len() + width - len, b' ');
        out.extend_from_slice(s.as_bytes());
    }
}

/// C-style `%e` from Rust's exponent formatting.
fn fmt_exp(v: f64, prec: usize, upper: bool) -> String {
    let s = format!("{v:.prec$e}");
    let (mant, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let (sign, digits) = match exp.strip_prefix('-') {
        Some(d) => ('-', d),
        None => ('+', exp),
    };
    let e = if upper { 'E' } else { 'e' };
    format!("{mant}{e}{sign}{digits:0>2}")
}

/// Decode one backslash escape of a printf format starting at `fb[i]`.
/// Returns the index after it, or `None` for `\c` (stop all output).
fn printf_escape(fb: &[u8], i: usize, out: &mut Vec<u8>) -> Option<usize> {
    let e = match fb.get(i + 1) {
        Some(e) => *e,
        None => {
            out.push(b'\\');
            return Some(i + 1);
        }
    };
    let mut j = i + 2;
    match e {
        b'n' => out.push(b'\n'),
        b't' => out.push(b'\t'),
        b'r' => out.push(b'\r'),
        b'a' => out.push(7),
        b'b' => out.push(8),
        b'e' | b'E' => out.push(27),
        b'f' => out.push(12),
        b'v' => out.push(11),
        b'\\' => out.push(b'\\'),
        b'"' => out.push(b'"'),
        b'\'' => out.push(b'\''),
        b'c' => return None,
        b'0'..=b'7' => {
            let mut v = 0u32;
            let mut n = 0;
            j = i + 1;
            while n < 3 && j < fb.len() && (b'0'..=b'7').contains(&fb[j]) {
                v = v * 8 + (fb[j] - b'0') as u32;
                j += 1;
                n += 1;
            }
            out.push(v as u8);
        }
        b'x' => {
            let mut v = 0u32;
            let mut n = 0;
            while n < 2 && j < fb.len() && fb[j].is_ascii_hexdigit() {
                v = v * 16 + (fb[j] as char).to_digit(16).unwrap_or(0);
                j += 1;
                n += 1;
            }
            if n == 0 {
                out.extend_from_slice(b"\\x");
            } else {
                out.push(v as u8);
            }
        }
        b'u' | b'U' => {
            let max = if e == b'u' { 4 } else { 8 };
            let mut v = 0u32;
            let mut n = 0;
            while n < max && j < fb.len() && fb[j].is_ascii_hexdigit() {
                v = v * 16 + (fb[j] as char).to_digit(16).unwrap_or(0);
                j += 1;
                n += 1;
            }
            let mut buf = [0u8; 4];
            let ch = char::from_u32(v).unwrap_or(char::REPLACEMENT_CHARACTER);
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
        other => {
            out.push(b'\\');
            out.push(other);
        }
    }
    Some(j)
}

pub(crate) async fn printf(c: &Cmd<'_>) -> CmdResult {
    let mut args = &c.args[1..];
    let mut into_var: Option<&str> = None;
    if args.first().map(|s| s.as_str()) == Some("-v") && args.len() >= 2 {
        if !is_name(&args[1]) {
            return c
                .fail(&format!("`{}': not a valid identifier", args[1]))
                .await;
        }
        into_var = Some(args[1].as_str());
        args = &args[2..];
    }
    if args.first().map(|s| s.as_str()) == Some("--") {
        args = &args[1..];
    }
    let fmt = match args.first() {
        Some(f) => f.as_str(),
        None => return c.usage("usage: printf format [arguments]").await,
    };
    let mut rest = &args[1..];
    let mut status = 0;
    let mut out: Vec<u8> = Vec::new();
    let fb = fmt.as_bytes();
    loop {
        let consumed_before = rest.len();
        let mut i = 0;
        while i < fb.len() {
            let ch = fb[i];
            if ch == b'\\' {
                match printf_escape(fb, i, &mut out) {
                    Some(next) => i = next,
                    None => {
                        c.out_bytes(&out).await?;
                        return Ok(status);
                    }
                }
                continue;
            }
            if ch != b'%' {
                out.push(ch);
                i += 1;
                continue;
            }
            i += 1;
            if i < fb.len() && fb[i] == b'%' {
                out.push(b'%');
                i += 1;
                continue;
            }
            // Flags, width, precision.
            let (mut left, mut zero, mut plus, mut space, mut alt) =
                (false, false, false, false, false);
            while i < fb.len() {
                match fb[i] {
                    b'-' => left = true,
                    b'0' => zero = true,
                    b'+' => plus = true,
                    b' ' => space = true,
                    b'#' => alt = true,
                    _ => break,
                }
                i += 1;
            }
            let next_arg = |rest: &mut &[String]| -> Option<String> {
                let a = rest.first().cloned();
                if a.is_some() {
                    *rest = &rest[1..];
                }
                a
            };
            let mut width = 0usize;
            if i < fb.len() && fb[i] == b'*' {
                i += 1;
                let w = next_arg(&mut rest)
                    .and_then(|a| a.parse::<i64>().ok())
                    .unwrap_or(0);
                if w < 0 {
                    left = true;
                }
                width = w.unsigned_abs() as usize;
            } else {
                while i < fb.len() && fb[i].is_ascii_digit() {
                    width = width * 10 + (fb[i] - b'0') as usize;
                    i += 1;
                }
            }
            let mut prec: Option<usize> = None;
            if i < fb.len() && fb[i] == b'.' {
                i += 1;
                let mut p = 0usize;
                if i < fb.len() && fb[i] == b'*' {
                    i += 1;
                    p = next_arg(&mut rest)
                        .and_then(|a| a.parse::<usize>().ok())
                        .unwrap_or(0);
                } else {
                    while i < fb.len() && fb[i].is_ascii_digit() {
                        p = p * 10 + (fb[i] - b'0') as usize;
                        i += 1;
                    }
                }
                prec = Some(p);
            }
            let width = width.min(4096);
            let prec = prec.map(|p| p.min(4096));
            // Length modifiers are accepted and ignored.
            while i < fb.len() && matches!(fb[i], b'l' | b'h' | b'z' | b'j' | b'q' | b'L') {
                i += 1;
            }
            let conv = if i < fb.len() { fb[i] } else { b'\0' };
            i += 1;
            match conv {
                b's' | b'b' | b'q' => {
                    let a = next_arg(&mut rest).unwrap_or_default();
                    let mut s = a;
                    if conv == b'b' {
                        let mut tmp = Vec::new();
                        let go_on = unescape_echo(&s, &mut tmp);
                        s = String::from_utf8_lossy(&tmp).into_owned();
                        if !go_on {
                            out.extend_from_slice(s.as_bytes());
                            c.out_bytes(&out).await?;
                            return Ok(status);
                        }
                    }
                    if let Some(p) = prec {
                        s = s.chars().take(p).collect();
                    }
                    pad(&mut out, &s, width, left, false);
                }
                b'c' => {
                    let a = next_arg(&mut rest).unwrap_or_default();
                    let s: String = a.chars().take(1).collect();
                    pad(&mut out, &s, width, left, false);
                }
                b'd' | b'i' | b'u' | b'x' | b'X' | b'o' => {
                    let a = next_arg(&mut rest);
                    let v = match &a {
                        None => 0,
                        Some(t) if t.is_empty() => 0,
                        Some(t) => match c_number(t) {
                            Some(v) => v,
                            None => {
                                c.err(&format!("sh: printf: {t}: invalid number\n")).await;
                                status = 1;
                                // Use the leading digits, like C's strtol.
                                let digits: String = t
                                    .trim()
                                    .chars()
                                    .enumerate()
                                    .take_while(|(k, ch)| {
                                        ch.is_ascii_digit() || (*k == 0 && *ch == '-')
                                    })
                                    .map(|(_, ch)| ch)
                                    .collect();
                                digits.parse().unwrap_or(0)
                            }
                        },
                    };
                    let mut s = match conv {
                        b'd' | b'i' => {
                            if plus && v >= 0 {
                                format!("+{v}")
                            } else if space && v >= 0 {
                                format!(" {v}")
                            } else {
                                v.to_string()
                            }
                        }
                        b'u' => (v as u64).to_string(),
                        b'x' => {
                            if alt && v != 0 {
                                format!("{v:#x}")
                            } else {
                                format!("{v:x}")
                            }
                        }
                        b'X' => {
                            if alt && v != 0 {
                                format!("0X{v:X}")
                            } else {
                                format!("{v:X}")
                            }
                        }
                        _ => {
                            if alt {
                                format!("0{v:o}")
                            } else {
                                format!("{v:o}")
                            }
                        }
                    };
                    if let Some(p) = prec {
                        let (sign, digits) = match s.as_bytes().first() {
                            Some(b'-') | Some(b'+') | Some(b' ') => s.split_at(1),
                            _ => ("", s.as_str()),
                        };
                        if digits.len() < p {
                            s = format!("{sign}{}{digits}", "0".repeat(p - digits.len()));
                        }
                    }
                    pad(&mut out, &s, width, left, zero && prec.is_none());
                }
                b'f' | b'F' | b'e' | b'E' | b'g' | b'G' => {
                    let a = next_arg(&mut rest);
                    let v = match &a {
                        None => 0.0,
                        Some(t) if t.is_empty() => 0.0,
                        Some(t) => match t.trim().parse::<f64>() {
                            Ok(v) => v,
                            Err(_) => {
                                c.err(&format!("sh: printf: {t}: invalid number\n")).await;
                                status = 1;
                                0.0
                            }
                        },
                    };
                    let p = prec.unwrap_or(6);
                    let mut s = match conv {
                        b'f' | b'F' => format!("{v:.p$}"),
                        b'e' => fmt_exp(v, p, false),
                        b'E' => fmt_exp(v, p, true),
                        _ => {
                            // %g: shortest of fixed and exponent notation.
                            let abs = if v < 0.0 { -v } else { v };
                            if abs != 0.0 && !(1e-4..1e16).contains(&abs) {
                                let e = fmt_exp(v, p.saturating_sub(1), conv == b'G');
                                // %g drops trailing zeros of the mantissa.
                                match e.split_once(['e', 'E']) {
                                    Some((m, x)) if m.contains('.') => format!(
                                        "{}{}{x}",
                                        m.trim_end_matches('0').trim_end_matches('.'),
                                        if conv == b'G' { 'E' } else { 'e' }
                                    ),
                                    _ => e,
                                }
                            } else {
                                let t = format!("{v:.p$}");
                                let t = if t.contains('.') {
                                    t.trim_end_matches('0').trim_end_matches('.').to_string()
                                } else {
                                    t
                                };
                                // At most `p` significant digits.
                                let sig = t.chars().filter(|c| c.is_ascii_digit()).count();
                                if sig > p.max(1) && t.contains('.') {
                                    let int_digits = t
                                        .split('.')
                                        .next()
                                        .unwrap_or("")
                                        .trim_start_matches('-')
                                        .len();
                                    let keep = p.max(1).saturating_sub(int_digits);
                                    let r = format!("{v:.keep$}");
                                    if r.contains('.') {
                                        r.trim_end_matches('0').trim_end_matches('.').to_string()
                                    } else {
                                        r
                                    }
                                } else {
                                    t
                                }
                            }
                        }
                    };
                    if plus && v >= 0.0 {
                        s.insert(0, '+');
                    } else if space && v >= 0.0 {
                        s.insert(0, ' ');
                    }
                    pad(&mut out, &s, width, left, zero);
                }
                b'\0' => out.push(b'%'),
                other => {
                    c.out_bytes(&out).await?;
                    c.err(&format!(
                        "sh: printf: %{}: invalid conversion specification\n",
                        other as char
                    ))
                    .await;
                    return Ok(1);
                }
            }
            if out.len() > 2048 && into_var.is_none() {
                c.out_bytes(&out).await?;
                out.clear();
            }
            if out.len() > c.limits().capture_max {
                return c.fail("output too large").await;
            }
        }
        // Reuse the format while arguments remain (and it consumes some).
        if rest.is_empty() || rest.len() == consumed_before {
            break;
        }
    }
    match into_var {
        Some(name) => {
            c.sh.assign(name, String::from_utf8_lossy(&out).into_owned())
        }
        None => c.out_bytes(&out).await?,
    }
    Ok(status)
}

fn quote_value(v: &str) -> String {
    let mut s = String::with_capacity(v.len() + 2);
    s.push('"');
    for ch in v.chars() {
        if matches!(ch, '"' | '\\' | '$' | '`') {
            s.push('\\');
        }
        s.push(ch);
    }
    s.push('"');
    s
}

pub(crate) async fn export(c: &Cmd<'_>) -> CmdResult {
    let args: Vec<&String> = c.args[1..].iter().filter(|a| a.as_str() != "--").collect();
    if args.is_empty() || args[0] == "-p" {
        let list = c.sh.st.borrow().exported();
        let mut out = String::new();
        for (k, v) in list {
            out.push_str(&format!("declare -x {k}={}\n", quote_value(&v)));
        }
        c.out(&out).await?;
        return Ok(0);
    }
    let mut status = 0;
    let unexport = args[0] == "-n";
    for a in args.iter().skip(unexport as usize) {
        let (name, value) = match a.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (a.as_str(), None),
        };
        if !is_name(name) {
            c.err(&format!("sh: export: `{a}': not a valid identifier\n"))
                .await;
            status = 1;
            continue;
        }
        let mut st = c.sh.st.borrow_mut();
        if let Some(v) = value {
            st.set(name, v.to_string());
        }
        match st.vars_mut().get_mut(name) {
            Some(var) => var.exported = !unexport,
            None if !unexport => {
                // `export NAME` of an unset variable: exported once it is assigned.
                st.vars_mut().insert(
                    name.to_string(),
                    Var {
                        value: Rc::from(""),
                        exported: true,
                    },
                );
            }
            None => {}
        }
    }
    Ok(status)
}

pub(crate) async fn unset(c: &Cmd<'_>) -> CmdResult {
    let mut funcs = false;
    for a in &c.args[1..] {
        match a.as_str() {
            "-f" => funcs = true,
            "-v" => funcs = false,
            name => {
                let mut st = c.sh.st.borrow_mut();
                let is_var = !funcs && st.vars.contains_key(name);
                if is_var {
                    st.vars_mut().remove(name);
                } else if st.funcs.contains_key(name) {
                    st.funcs_mut().remove(name);
                }
            }
        }
    }
    Ok(0)
}

pub(crate) async fn set(c: &Cmd<'_>) -> CmdResult {
    if c.args.len() == 1 {
        let vars: Vec<(String, String)> =
            c.sh.st
                .borrow()
                .vars
                .iter()
                .map(|(k, v)| (k.clone(), v.value.to_string()))
                .collect();
        let mut out = String::new();
        for (k, v) in vars {
            out.push_str(&format!("{k}={}\n", quote_value(&v)));
        }
        c.out(&out).await?;
        return Ok(0);
    }
    let mut i = 1;
    while i < c.args.len() {
        let a = c.args[i].as_str();
        if a == "--" || a == "-" {
            c.sh.st.borrow_mut().args = c.args[i + 1..].to_vec();
            return Ok(0);
        }
        let on = a.starts_with('-');
        if !(on || a.starts_with('+')) {
            c.sh.st.borrow_mut().args = c.args[i..].to_vec();
            return Ok(0);
        }
        let mut st = c.sh.st.borrow_mut();
        for f in a[1..].chars() {
            match f {
                'e' => st.errexit = on,
                'u' => st.nounset = on,
                'x' => st.xtrace = on,
                'o' => {
                    i += 1;
                    match c.args.get(i).map(|s| s.as_str()) {
                        Some("errexit") => st.errexit = on,
                        Some("nounset") => st.nounset = on,
                        Some("xtrace") => st.xtrace = on,
                        Some("pipefail") => st.pipefail = on,
                        // Other options (noglob, posix, ...) have no effect here.
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    Ok(0)
}

pub(crate) async fn shift(c: &Cmd<'_>) -> CmdResult {
    let n: usize = match c.args.get(1) {
        Some(a) => match a.parse() {
            Ok(n) => n,
            Err(_) => return c.fail(&format!("{a}: numeric argument required")).await,
        },
        None => 1,
    };
    let mut st = c.sh.st.borrow_mut();
    if n > st.args.len() {
        return Ok(1);
    }
    st.args.drain(..n);
    Ok(0)
}

fn status_arg(c: &Cmd<'_>) -> i32 {
    match c.args.get(1).and_then(|a| a.parse::<i64>().ok()) {
        Some(n) => (n & 0xff) as i32,
        None => c.sh.status(),
    }
}

pub(crate) async fn exit(c: &Cmd<'_>) -> CmdResult {
    Err(Stop::Ctl(Ctl::Exit(status_arg(c))))
}

pub(crate) async fn ret(c: &Cmd<'_>) -> CmdResult {
    let outside = {
        let st = c.sh.st.borrow();
        st.locals.is_empty() && st.sourced == 0
    };
    if outside {
        c.err("sh: return: can only `return' from a function or sourced script\n")
            .await;
        return Ok(2);
    }
    Err(Stop::Ctl(Ctl::Return(status_arg(c))))
}

pub(crate) async fn break_continue(c: &Cmd<'_>) -> CmdResult {
    let n: u32 = c
        .args
        .get(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(1)
        .max(1);
    let depth = c.sh.st.borrow().loop_depth;
    if depth == 0 {
        c.err(&format!(
            "sh: {}: only meaningful in a `for', `while', or `until' loop\n",
            c.name()
        ))
        .await;
        return Ok(0);
    }
    let n = n.min(depth);
    Err(Stop::Ctl(if c.name() == "break" {
        Ctl::Break(n)
    } else {
        Ctl::Continue(n)
    }))
}

pub(crate) async fn eval(c: &Cmd<'_>) -> CmdResult {
    let text = c.args[1..].join(" ");
    Ok(c.sh.run_text(&text, c.io).await?)
}

/// Read a whole (script) file into a string, bounded by the capture limit.
async fn read_script(c: &Cmd<'_>, arg: &str) -> Result<String, String> {
    let limit = c.limits().capture_max;
    let p = c.path(arg);
    let f = c
        .vfs()
        .open(&p, OpenFlags::READ)
        .await
        .map_err(|e| format!("{arg}: {e}"))?;
    let mut data = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        let n = f.read(&mut buf).await.map_err(|e| format!("{arg}: {e}"))?;
        if n == 0 {
            break;
        }
        if data.len() + n > limit {
            return Err(format!("{arg}: script larger than {limit} bytes"));
        }
        data.extend_from_slice(&buf[..n]);
    }
    let _ = f.close().await;
    if data.contains(&0) {
        return Err(format!("{arg}: cannot execute binary file"));
    }
    String::from_utf8(data).map_err(|_| format!("{arg}: not valid UTF-8 text"))
}

pub(crate) async fn source(c: &Cmd<'_>) -> CmdResult {
    let file = match c.args.get(1) {
        Some(f) => f,
        None => return c.usage("filename argument required").await,
    };
    let text = match read_script(c, file).await {
        Ok(t) => t,
        Err(msg) => {
            c.err(&format!("sh: {msg}\n")).await;
            return Ok(1);
        }
    };
    let saved = if c.args.len() > 2 {
        Some(core::mem::replace(
            &mut c.sh.st.borrow_mut().args,
            c.args[2..].to_vec(),
        ))
    } else {
        None
    };
    c.sh.st.borrow_mut().sourced += 1;
    let r = c.sh.run_text(&text, c.io).await;
    {
        let mut st = c.sh.st.borrow_mut();
        st.sourced = st.sourced.saturating_sub(1);
    }
    if let Some(a) = saved {
        c.sh.st.borrow_mut().args = a;
    }
    match r {
        Err(Ctl::Return(s)) => Ok(s),
        other => Ok(other?),
    }
}

/// Run script text in a child shell with the given positional parameters.
async fn run_child(
    sh: &Interp,
    text: &str,
    arg0: &str,
    args: &[String],
    flags: &str,
    io: &Io,
) -> i32 {
    let sub = sh.subshell();
    {
        let mut st = sub.st.borrow_mut();
        st.arg0 = arg0.to_string();
        st.args = args.to_vec();
        st.loop_depth = 0;
        st.locals.clear();
        st.sourced = 0;
        // Functions and options are not inherited by a child shell;
        // only exported variables are.
        st.funcs_mut().clear();
        st.vars_mut().retain(|_, v| v.exported);
        st.errexit = flags.contains('e');
        st.nounset = flags.contains('u');
        st.xtrace = flags.contains('x');
        st.pipefail = false;
    }
    let s = match sub.run_text(text, io).await {
        Ok(s) | Err(Ctl::Exit(s)) | Err(Ctl::Return(s)) => s,
        Err(_) => sub.status(),
    };
    sub.top_status(s)
}

pub(crate) async fn sh(c: &Cmd<'_>) -> CmdResult {
    let mut flags = String::new();
    let mut i = 1;
    let mut command: Option<&String> = None;
    while i < c.args.len() {
        let a = c.args[i].as_str();
        if a == "--version" {
            c.out(&format!(
                "{} (stationfs {}): emulated POSIX-like shell, see `help`\n",
                c.name(),
                env!("CARGO_PKG_VERSION")
            ))
            .await?;
            return Ok(0);
        }
        if a == "-c" {
            command = c.args.get(i + 1);
            if command.is_none() {
                return c.usage("-c: option requires an argument").await;
            }
            i += 2;
            break;
        }
        if a == "-o" || a == "+o" {
            i += 2;
            continue;
        }
        if a == "--" {
            i += 1;
            break;
        }
        if a.starts_with("--") {
            // --login, --norc, --noprofile, --posix: nothing to do.
            i += 1;
            continue;
        }
        if a.len() > 1 && a.starts_with('-') {
            if let Some(rest) = a.strip_suffix('c') {
                // Combined flags ending in c: `-ec`, `-lc`, `-xc`.
                flags.push_str(&rest[1..]);
                command = c.args.get(i + 1);
                if command.is_none() {
                    return c.usage("-c: option requires an argument").await;
                }
                i += 2;
                break;
            }
            flags.push_str(&a[1..]);
            i += 1;
            continue;
        }
        break;
    }
    if let Some(text) = command {
        let arg0 = c.args.get(i).map(|s| s.as_str()).unwrap_or("sh");
        let rest = if i < c.args.len() {
            &c.args[i + 1..]
        } else {
            &[]
        };
        return Ok(run_child(c.sh, text, arg0, rest, &flags, c.io).await);
    }
    if let Some(file) = c.args.get(i) {
        let text = match read_script(c, file).await {
            Ok(t) => t,
            Err(msg) => {
                c.err(&format!("{}: {msg}\n", c.name())).await;
                return Ok(127);
            }
        };
        return Ok(run_child(c.sh, &text, file, &c.args[i + 1..], &flags, c.io).await);
    }
    // No operand: the script comes from stdin (`echo cmd | sh`).
    if matches!(c.io.stdin, Stream::Null) {
        return c
            .fail("no script given (interactive use is not supported): use sh -c 'cmd' or sh FILE")
            .await;
    }
    let limit = c.limits().capture_max;
    let mut data = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        let n = c.io.stdin.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        if data.len() + n > limit {
            return c.fail(&format!("script larger than {limit} bytes")).await;
        }
        data.extend_from_slice(&buf[..n]);
    }
    let text = String::from_utf8_lossy(&data).into_owned();
    let io = Io {
        stdin: Stream::Null,
        stdout: c.io.stdout.clone(),
        stderr: c.io.stderr.clone(),
    };
    Ok(run_child(c.sh, &text, "sh", &[], &flags, &io).await)
}

/// A command given as a path: run a shell script or a wasm app.
pub(crate) async fn run_path(c: &Cmd<'_>) -> CmdResult {
    let name = c.name();
    let abs = c.path(name);
    match c.vfs().stat(&abs).await {
        Err(e) => {
            c.err(&format!("sh: {name}: {e}\n")).await;
            return Ok(127);
        }
        Ok(m) if m.kind == FileType::Dir => {
            c.err(&format!("sh: {name}: Is a directory\n")).await;
            return Ok(126);
        }
        Ok(m) if m.kind == FileType::Device => {
            c.err(&format!("sh: {name}: Permission denied\n")).await;
            return Ok(126);
        }
        Ok(_) => {}
    }
    // Look at the first bytes: wasm module, shebang, or plain script.
    let mut head = [0u8; 64];
    let n = match c.vfs().open(&abs, OpenFlags::READ).await {
        Ok(f) => {
            let n = f.read_full(&mut head).await.unwrap_or(0);
            let _ = f.close().await;
            n
        }
        Err(e) => {
            c.err(&format!("sh: {name}: {e}\n")).await;
            return Ok(126);
        }
    };
    let head = &head[..n];
    if head.starts_with(b"\0asm") {
        return super::device::run_app(c, &abs, &c.args[1..]).await;
    }
    if let Some(line) = head.strip_prefix(b"#!") {
        let line =
            String::from_utf8_lossy(line.split(|b| *b == b'\n').next().unwrap_or(b"")).into_owned();
        let interp = line.split_whitespace().last().unwrap_or("");
        let base = path::basename(interp);
        let first = path::basename(line.split_whitespace().next().unwrap_or(""));
        let is_sh = |b: &str| matches!(b, "sh" | "bash" | "dash" | "ash" | "zsh");
        if !(is_sh(first) || (first == "env" && is_sh(base)) || line.contains("sh -")) {
            c.err(&format!(
                "sh: {name}: {}: bad interpreter: No such file or directory\nhint: only shell scripts and wasm apps run here (see /README.md)\n",
                line.trim()
            ))
            .await;
            return Ok(126);
        }
    }
    let text = match read_script(c, name).await {
        Ok(t) => t,
        Err(msg) => {
            c.err(&format!("sh: {msg}\n")).await;
            return Ok(126);
        }
    };
    Ok(run_child(c.sh, &text, name, &c.args[1..], "", c.io).await)
}

pub(crate) async fn read(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "rsp:n:d:t:a:u:");
    if o.has('a') {
        return c.fail("-a: arrays are not supported").await;
    }
    if let Some(p) = o.val('p') {
        c.err(p).await;
    }
    let raw = o.has('r');
    let delim = match o.val('d') {
        Some(d) => d.bytes().next().unwrap_or(0),
        None => b'\n',
    };
    let max_chars: Option<usize> = o.val('n').and_then(|n| n.parse().ok());
    let limit = c.limits().max_line;
    let mut line: Vec<u8> = Vec::new();
    let mut got_delim = false;
    // `read` must not consume input beyond its line. Pipes are read byte by
    // byte; a seekable file is read in blocks and the rest is given back.
    let file =
        c.io.stdin
            .as_file()
            .filter(|_| !matches!(c.io.stdin, Stream::Null));
    let seekable = match file {
        Some(f) => f.seek(vfs::SeekFrom::Current(0)).await.is_ok(),
        None => false,
    };
    let mut block = [0u8; 64];
    let (mut have, mut used) = (0usize, 0usize);
    let mut pending_backslash = false;
    'outer: loop {
        if used == have {
            let want = if seekable { block.len() } else { 1 };
            have = c.io.stdin.read(&mut block[..want]).await?;
            used = 0;
            if have == 0 {
                break;
            }
        }
        while used < have {
            if max_chars.is_some_and(|m| line.len() >= m) {
                got_delim = true;
                break 'outer;
            }
            let ch = block[used];
            used += 1;
            if pending_backslash {
                pending_backslash = false;
                if ch == b'\n' {
                    continue;
                }
            } else if ch == delim {
                got_delim = true;
                break 'outer;
            } else if ch == b'\\' && !raw {
                pending_backslash = true;
                continue;
            }
            if line.len() < limit {
                line.push(ch);
            }
        }
    }
    if seekable && used < have {
        if let Some(f) = file {
            let _ = f
                .seek(vfs::SeekFrom::Current(-((have - used) as i64)))
                .await;
        }
    }
    let text = String::from_utf8_lossy(&line).into_owned();
    let ifs = c.sh.var("IFS").unwrap_or_else(|| " \t\n".to_string());
    let is_ws = |ch: char| ifs.contains(ch) && ch.is_whitespace();
    let names: Vec<&str> = if o.args.is_empty() {
        alloc::vec!["REPLY"]
    } else {
        o.args.iter().map(|s| s.as_str()).collect()
    };
    for n in &names {
        if !is_name(n) {
            return c.fail(&format!("`{n}': not a valid identifier")).await;
        }
    }
    if names.len() == 1 && o.args.is_empty() {
        c.sh.assign("REPLY", text);
    } else {
        let mut rest = text.trim_matches(is_ws);
        for (i, name) in names.iter().enumerate() {
            if i + 1 == names.len() {
                c.sh.assign(name, rest.trim_end_matches(is_ws).to_string());
                break;
            }
            let end = rest.find(|ch| ifs.contains(ch)).unwrap_or(rest.len());
            c.sh.assign(name, rest[..end].to_string());
            let mut tail = &rest[end..];
            // Skip one delimiter with its surrounding IFS whitespace.
            tail = tail.trim_start_matches(is_ws);
            if let Some(ch) = tail.chars().next() {
                if ifs.contains(ch) && !ch.is_whitespace() {
                    tail = &tail[ch.len_utf8()..];
                }
            }
            rest = tail.trim_start_matches(is_ws);
        }
    }
    Ok(if got_delim { 0 } else { 1 })
}

fn job_status(s: JobState) -> i32 {
    match s {
        JobState::Exited(c) => c,
        JobState::Killed => 143,
        JobState::Running => 0,
    }
}

pub(crate) async fn wait(c: &Cmd<'_>) -> CmdResult {
    let ids: Vec<&String> = c.args[1..].iter().filter(|a| !a.starts_with('-')).collect();
    if ids.is_empty() {
        let jobs: Vec<_> = c.sh.core.jobs.all.borrow().clone();
        for j in jobs {
            j.wait().await;
        }
        return Ok(0);
    }
    let mut status = 0;
    for id in ids {
        match resolve_job(c, id) {
            Some(j) => status = job_status(j.wait().await),
            None => {
                c.err(&format!(
                    "sh: wait: pid {id} is not a child of this shell\n"
                ))
                .await;
                status = 127;
            }
        }
    }
    Ok(status)
}

fn resolve_job(c: &Cmd<'_>, spec: &str) -> Option<Rc<crate::interp::Job>> {
    let jobs = &c.sh.core.jobs;
    if let Some(n) = spec.strip_prefix('%') {
        let n: u32 = n.parse().ok()?;
        return jobs.find(n + 999);
    }
    let id: u32 = spec.parse().ok()?;
    jobs.find(id)
}

fn fmt_elapsed(secs: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60
    )
}

pub(crate) async fn jobs(c: &Cmd<'_>) -> CmdResult {
    let list: Vec<_> = c.sh.core.jobs.all.borrow().clone();
    let now = Instant::now();
    let mut out = String::new();
    if c.name() == "ps" {
        out.push_str("    PID STAT     TIME COMMAND\n");
        let up = now.duration_since(c.sh.core.boot).as_secs();
        out.push_str(&format!("{:>7} {:<4} {} sh\n", 1, "S", fmt_elapsed(up)));
        for j in list.iter().filter(|j| j.state.get() == JobState::Running) {
            let t = now.duration_since(j.started).as_secs();
            out.push_str(&format!(
                "{:>7} {:<4} {} {}\n",
                j.id,
                "R",
                fmt_elapsed(t),
                j.command
            ));
        }
        out.push_str(&format!("{:>7} {:<4} {} ps\n", 2, "R", fmt_elapsed(0)));
    } else {
        for j in &list {
            let state = match j.state.get() {
                JobState::Running => "Running".to_string(),
                JobState::Exited(0) => "Done".to_string(),
                JobState::Exited(n) => format!("Exit {n}"),
                JobState::Killed => "Terminated".to_string(),
            };
            out.push_str(&format!(
                "[{}]  {} {:<12} {}   (output: {})\n",
                j.id - 999,
                j.id,
                state,
                j.command,
                j.log_path
            ));
        }
    }
    c.out(&out).await?;
    Ok(0)
}

pub(crate) async fn kill(c: &Cmd<'_>) -> CmdResult {
    let mut status = 0;
    let mut any = false;
    let mut skip_next = false;
    for a in &c.args[1..] {
        if skip_next {
            skip_next = false;
            continue;
        }
        if a == "-s" || a == "-n" {
            skip_next = true;
            continue;
        }
        if a == "-l" {
            c.out("TERM KILL INT HUP (all signals stop the job)\n")
                .await?;
            return Ok(0);
        }
        if a.starts_with('-') && a.len() > 1 {
            continue;
        }
        any = true;
        if c.name() != "kill" {
            // pkill / killall: match by command text.
            let list: Vec<_> = c.sh.core.jobs.all.borrow().clone();
            let mut hit = false;
            for j in list {
                if j.state.get() == JobState::Running && j.command.contains(a.as_str()) {
                    j.cancel.cancel();
                    hit = true;
                }
            }
            if !hit {
                status = 1;
            }
            continue;
        }
        match resolve_job(c, a) {
            Some(j) if j.state.get() == JobState::Running => j.cancel.cancel(),
            _ => {
                c.err(&format!("sh: kill: ({a}) - No such process\n")).await;
                status = 1;
            }
        }
    }
    if !any {
        return c.usage("usage: kill PID|%JOB...").await;
    }
    // Let the killed jobs finish before the next command looks at them.
    embassy_futures::yield_now().await;
    Ok(status)
}

pub(crate) async fn local(c: &Cmd<'_>) -> CmdResult {
    let scoped = c.name() != "readonly";
    if c.name() == "local" && c.sh.st.borrow().locals.is_empty() {
        c.err("sh: local: can only be used in a function\n").await;
        return Ok(1);
    }
    let mut export_it = false;
    let mut status = 0;
    for a in &c.args[1..] {
        if a.starts_with('-') || a.starts_with('+') {
            if a.contains('a') || a.contains('A') {
                return c.fail("arrays are not supported").await;
            }
            if a.contains('x') {
                export_it = true;
            }
            if a.contains('p') || a.contains('f') || a.contains('F') {
                return c.fail(&format!("{a}: option not supported")).await;
            }
            continue;
        }
        let (name, value) = match a.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (a.as_str(), None),
        };
        if !is_name(name) {
            c.err(&format!(
                "sh: {}: `{a}': not a valid identifier\n",
                c.name()
            ))
            .await;
            status = 1;
            continue;
        }
        let mut st = c.sh.st.borrow_mut();
        let old = st.vars.get(name).cloned();
        if scoped {
            if let Some(frame) = st.locals.last_mut() {
                if !frame.iter().any(|(n, _)| n == name) {
                    frame.push((name.to_string(), old.clone()));
                }
            }
        }
        match value {
            Some(v) => st.set(name, v),
            None => {
                // `local x` makes x empty in the function scope.
                if scoped && !st.locals.is_empty() {
                    st.set(name, String::new());
                }
            }
        }
        if export_it {
            if let Some(v) = st.vars_mut().get_mut(name) {
                v.exported = true;
            }
        }
    }
    Ok(status)
}

pub(crate) async fn trap(c: &Cmd<'_>) -> CmdResult {
    if c.args.len() > 1 && !c.sh.st.borrow().trap_warned {
        c.sh.st.borrow_mut().trap_warned = true;
        c.err("sh: trap: traps are not supported (ignored); clean up explicitly at the end of the script\n")
            .await;
    }
    Ok(0)
}

/// Describe how a name would be run: `None` if it is not a command.
async fn lookup(c: &Cmd<'_>, name: &str) -> Option<(&'static str, String)> {
    if c.sh.st.borrow().funcs.contains_key(name) {
        return Some(("function", name.to_string()));
    }
    if super::is_builtin(name) {
        return Some(("builtin", format!("/bin/{name}")));
    }
    if c.sh
        .core
        .externals
        .borrow()
        .iter()
        .any(|e| e.name() == name)
    {
        return Some(("command", format!("/bin/{name}")));
    }
    if name.contains('/') && c.vfs().stat(&c.path(name)).await.is_ok_and(|m| m.is_file()) {
        return Some(("file", name.to_string()));
    }
    None
}

pub(crate) async fn command(c: &Cmd<'_>) -> CmdResult {
    let args = &c.args[1..];
    match args.first().map(|s| s.as_str()) {
        None => Ok(0),
        Some("-v") | Some("-V") => {
            let mut status = 1;
            for name in &args[1..] {
                if let Some((kind, p)) = lookup(c, name).await {
                    let line = match kind {
                        "function" | "builtin" => format!("{name}\n"),
                        _ => format!("{p}\n"),
                    };
                    c.out(&line).await?;
                    status = 0;
                }
            }
            Ok(status)
        }
        Some("-p") => Ok(super::dispatch(c.sh, &args[1..], c.io).await?),
        Some(_) => Ok(super::dispatch(c.sh, args, c.io).await?),
    }
}

pub(crate) async fn type_cmd(c: &Cmd<'_>) -> CmdResult {
    let which = c.name() == "which";
    let mut status = 0;
    let names: Vec<&String> = c.args[1..].iter().filter(|a| !a.starts_with('-')).collect();
    if names.is_empty() {
        return Ok(if which { 1 } else { 0 });
    }
    for name in names {
        match lookup(c, name).await {
            Some((kind, p)) => {
                let line = if which {
                    format!("{p}\n")
                } else {
                    match kind {
                        "function" => format!("{name} is a function\n"),
                        "builtin" => format!("{name} is a shell builtin\n"),
                        _ => format!("{name} is {p}\n"),
                    }
                };
                c.out(&line).await?;
            }
            None => {
                if !which {
                    c.err(&format!("sh: type: {name}: not found\n")).await;
                }
                status = 1;
            }
        }
    }
    Ok(status)
}

pub(crate) async fn exec(c: &Cmd<'_>) -> CmdResult {
    if c.args.len() < 2 {
        return c
            .fail("persistent redirections are not supported; redirect each command or use { ...; } > file")
            .await;
    }
    let s = c.sh.run_argv(&c.args[1..], c.io).await?;
    Err(Stop::Ctl(Ctl::Exit(s)))
}

pub(crate) async fn time(c: &Cmd<'_>) -> CmdResult {
    let args: &[String] = if c.args.get(1).map(|s| s.as_str()) == Some("-p") {
        &c.args[2..]
    } else {
        &c.args[1..]
    };
    let start = Instant::now();
    let r = if args.is_empty() {
        Ok(0)
    } else {
        c.sh.run_argv(args, c.io).await
    };
    let ms = Instant::now().duration_since(start).as_millis();
    c.err(&format!(
        "\nreal\t{}m{}.{:03}s\nuser\t0m0.000s\nsys\t0m0.000s\n",
        ms / 60000,
        (ms / 1000) % 60,
        ms % 1000
    ))
    .await;
    Ok(r?)
}

/// Parse `1.5`, `2s`, `3m`, `1h`, `0.5d` into milliseconds.
fn parse_duration_ms(s: &str) -> Option<u64> {
    let (num, mul) = match s.chars().last()? {
        's' => (&s[..s.len() - 1], 1000.0),
        'm' => (&s[..s.len() - 1], 60_000.0),
        'h' => (&s[..s.len() - 1], 3_600_000.0),
        'd' => (&s[..s.len() - 1], 86_400_000.0),
        _ => (s, 1000.0),
    };
    let v: f64 = num.parse().ok()?;
    if !(0.0..=1e9).contains(&v) {
        return None;
    }
    Some((v * mul) as u64)
}

pub(crate) async fn timeout(c: &Cmd<'_>) -> CmdResult {
    let mut i = 1;
    while i < c.args.len() {
        match c.args[i].as_str() {
            "-s" | "-k" | "--signal" | "--kill-after" => i += 2,
            a if a.starts_with('-') && a.len() > 1 && !a.as_bytes()[1].is_ascii_digit() => i += 1,
            _ => break,
        }
    }
    let ms = match c.args.get(i).and_then(|a| parse_duration_ms(a)) {
        Some(ms) => ms,
        None => return c.usage("usage: timeout SECONDS command [args...]").await,
    };
    let rest = &c.args[(i + 1).min(c.args.len())..];
    if rest.is_empty() {
        return c.usage("usage: timeout SECONDS command [args...]").await;
    }
    use embassy_futures::select::{select, Either};
    match select(
        c.sh.run_argv(rest, c.io),
        Timer::after(Duration::from_millis(ms)),
    )
    .await
    {
        Either::First(r) => Ok(r?),
        Either::Second(()) => Ok(124),
    }
}

pub(crate) async fn passthrough(c: &Cmd<'_>) -> CmdResult {
    let mut i = 1;
    while i < c.args.len() {
        let a = c.args[i].as_str();
        if a == "-n" {
            i += 2;
        } else if a.starts_with('-') {
            i += 1;
        } else {
            break;
        }
    }
    if i >= c.args.len() {
        return c.usage("missing command").await;
    }
    Ok(c.sh.run_argv(&c.args[i..], c.io).await?)
}

pub(crate) async fn xargs(c: &Cmd<'_>) -> CmdResult {
    // Options end at the first operand (the command), so parse by hand.
    let mut per_call: Option<usize> = None;
    let mut replace: Option<String> = None;
    let mut null_sep = false;
    let mut delim: Option<u8> = None;
    let mut no_run_if_empty = false;
    let mut trace = false;
    let mut i = 1;
    while i < c.args.len() {
        let a = c.args[i].as_str();
        match a {
            "-n" | "-L" | "-l" => {
                per_call = c.args.get(i + 1).and_then(|v| v.parse().ok());
                i += 2;
            }
            "-I" => {
                replace = c.args.get(i + 1).cloned();
                i += 2;
            }
            "-i" => {
                replace = Some("{}".to_string());
                i += 1;
            }
            "-d" => {
                delim = c.args.get(i + 1).map(|d| match d.as_str() {
                    "\\n" => b'\n',
                    "\\t" => b'\t',
                    o => o.bytes().next().unwrap_or(b'\n'),
                });
                i += 2;
            }
            "-0" | "--null" => {
                null_sep = true;
                i += 1;
            }
            "-r" | "--no-run-if-empty" => {
                no_run_if_empty = true;
                i += 1;
            }
            "-t" => {
                trace = true;
                i += 1;
            }
            "-P" => i += 2,
            _ if a.starts_with("-I") => {
                replace = Some(a[2..].to_string());
                i += 1;
            }
            _ if a.starts_with("-n") && a[2..].parse::<usize>().is_ok() => {
                per_call = a[2..].parse().ok();
                i += 1;
            }
            _ if a.starts_with('-') && a.len() > 1 => {
                return c.usage(&format!("invalid option '{a}'")).await;
            }
            _ => break,
        }
    }
    let base: Vec<String> = if i < c.args.len() {
        c.args[i..].to_vec()
    } else {
        alloc::vec!["echo".to_string()]
    };
    // Tokenise stdin.
    let limit = c.limits().sort_max;
    let mut data = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        let n = c.io.stdin.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        if data.len() + n > limit {
            return c.fail(&format!("input larger than {limit} bytes")).await;
        }
        data.extend_from_slice(&buf[..n]);
    }
    let text = String::from_utf8_lossy(&data).into_owned();
    let mut items: Vec<String> = Vec::new();
    if null_sep || delim.is_some() || replace.is_some() {
        let d = if null_sep {
            '\0'
        } else {
            delim.map(|b| b as char).unwrap_or('\n')
        };
        for piece in text.split(d) {
            if !piece.is_empty() {
                items.push(piece.to_string());
            }
        }
    } else {
        // Whitespace-separated with quotes and backslashes.
        let mut cur = String::new();
        let mut have = false;
        let mut chars = text.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '\'' | '"' => {
                    have = true;
                    for q in chars.by_ref() {
                        if q == ch {
                            break;
                        }
                        cur.push(q);
                    }
                }
                '\\' => {
                    if let Some(n) = chars.next() {
                        cur.push(n);
                        have = true;
                    }
                }
                w if w.is_whitespace() => {
                    if have {
                        items.push(core::mem::take(&mut cur));
                        have = false;
                    }
                }
                o => {
                    cur.push(o);
                    have = true;
                }
            }
        }
        if have {
            items.push(cur);
        }
    }
    let io = Io {
        stdin: Stream::Null,
        stdout: c.io.stdout.clone(),
        stderr: c.io.stderr.clone(),
    };
    let mut status = 0;
    let mut batches: Vec<Vec<String>> = Vec::new();
    if let Some(rep) = &replace {
        for item in &items {
            batches.push(base.iter().map(|a| a.replace(rep.as_str(), item)).collect());
        }
    } else if items.is_empty() {
        if !no_run_if_empty {
            batches.push(base.clone());
        }
    } else {
        let chunk = per_call.unwrap_or(256).max(1);
        for group in items.chunks(chunk) {
            let mut argv = base.clone();
            argv.extend(group.iter().cloned());
            batches.push(argv);
        }
    }
    drop(items);
    for argv in batches {
        if trace {
            c.err(&format!("{}\n", argv.join(" "))).await;
        }
        let s = c.sh.run_argv(&argv, &io).await?;
        if s == 255 {
            status = 124;
            break;
        } else if s != 0 && status == 0 {
            status = 123;
        }
    }
    Ok(status)
}

pub(crate) async fn sleep(c: &Cmd<'_>) -> CmdResult {
    if c.args.len() < 2 {
        return c.usage("missing operand").await;
    }
    let mut total = 0u64;
    for a in &c.args[1..] {
        let ms = if c.name() == "usleep" {
            a.parse::<u64>().ok().map(|us| us / 1000)
        } else {
            parse_duration_ms(a)
        };
        match ms {
            Some(ms) => total = total.saturating_add(ms),
            None => return c.fail(&format!("invalid time interval '{a}'")).await,
        }
    }
    Timer::after(Duration::from_millis(total)).await;
    Ok(0)
}

pub(crate) async fn env(c: &Cmd<'_>) -> CmdResult {
    if c.name() == "printenv" {
        let names = &c.args[1..];
        if names.is_empty() {
            let mut out = String::new();
            for (k, v) in c.sh.st.borrow().exported() {
                out.push_str(&format!("{k}={v}\n"));
            }
            c.out(&out).await?;
            return Ok(0);
        }
        let mut status = 0;
        for n in names {
            let v =
                c.sh.st
                    .borrow()
                    .vars
                    .get(n.as_str())
                    .filter(|v| v.exported)
                    .map(|v| v.value.clone());
            match v {
                Some(v) => c.out(&format!("{v}\n")).await?,
                None => status = 1,
            }
        }
        return Ok(status);
    }
    let sub = c.sh.subshell();
    let mut i = 1;
    while i < c.args.len() {
        let a = c.args[i].as_str();
        if a == "-i" || a == "-" {
            sub.st.borrow_mut().vars_mut().retain(|_, v| !v.exported);
        } else if a == "-u" {
            i += 1;
            if let Some(n) = c.args.get(i) {
                sub.st.borrow_mut().vars_mut().remove(n.as_str());
            }
        } else if let Some((k, v)) = a.split_once('=') {
            if !is_name(k) {
                break;
            }
            sub.st.borrow_mut().vars_mut().insert(
                k.to_string(),
                Var {
                    value: Rc::from(v),
                    exported: true,
                },
            );
        } else {
            break;
        }
        i += 1;
    }
    if i >= c.args.len() {
        let mut out = String::new();
        for (k, v) in sub.st.borrow().exported() {
            out.push_str(&format!("{k}={v}\n"));
        }
        c.out(&out).await?;
        return Ok(0);
    }
    match sub.run_argv(&c.args[i..], c.io).await {
        Ok(s) | Err(Ctl::Exit(s)) | Err(Ctl::Return(s)) => Ok(s),
        Err(_) => Ok(0),
    }
}

pub(crate) async fn help(c: &Cmd<'_>) -> CmdResult {
    if let Some(name) = c.args.get(1) {
        let key = super::help_alias(name);
        if let Some(t) = super::help_text(key) {
            c.out(&format!("usage: {t}\n")).await?;
            return Ok(0);
        }
        let ext =
            c.sh.core
                .externals
                .borrow()
                .iter()
                .find(|e| e.name() == name.as_str())
                .map(|e| e.help().to_string());
        return match ext {
            Some(h) => {
                c.out(&format!("{h}\n")).await?;
                Ok(0)
            }
            None => {
                c.fail(&format!("no help for '{name}' (run `help` for the list)"))
                    .await
            }
        };
    }
    let mut out = String::from(
        "MicroStation shell (no OS underneath: these commands are all there is).\nRead /README.md first; /API.md describes apps.\n\n",
    );
    for cat in [
        "files", "text", "shell", "system", "device", "network", "apps",
    ] {
        out.push_str(&format!("{cat:<8}"));
        for (k, n, _) in HELP {
            if *k == cat {
                out.push(' ');
                out.push_str(n);
            }
        }
        out.push('\n');
    }
    let ext: Vec<String> =
        c.sh.core
            .externals
            .borrow()
            .iter()
            .map(|e| e.name().to_string())
            .collect();
    if !ext.is_empty() {
        out.push_str(&format!("{:<8} {}\n", "extra", ext.join(" ")));
    }
    out.push_str(
        "\nSyntax: quotes, $VAR ${VAR:-x} $(cmd) $((expr)), ; && || ! |, > >> < 2> 2>&1 &>, <<EOF heredocs,\nglobs * ? [..]",
    );
    // brace expansion belongs to the `extra` tier
    if cfg!(feature = "extra") {
        out.push_str(" {a,b}");
    }
    out.push_str(
        ", if/for/while/case, functions, cmd & (background, output in /tmp/terminals).\nNot available: python, compilers, package managers, awk, interactive editors.\n`help CMD` or `CMD --help` shows usage. Special files: /dev/screen.png, /dev/mic.wav, /proc/*.\n",
    );
    c.out(&out).await?;
    Ok(0)
}

pub(crate) async fn seq(c: &Cmd<'_>) -> CmdResult {
    let mut sep = "\n".to_string();
    let mut width = false;
    let mut nums: Vec<&str> = Vec::new();
    let mut i = 1;
    while i < c.args.len() {
        let a = c.args[i].as_str();
        if a == "-s" {
            i += 1;
            sep = c.args.get(i).cloned().unwrap_or_default();
        } else if a.starts_with("-s") && a.len() > 2 {
            sep = a[2..].to_string();
        } else if a == "-w" {
            width = true;
        } else {
            nums.push(a);
        }
        i += 1;
    }
    let parse = |s: &str| s.parse::<i64>().ok();
    let (first, step, last) = match nums.as_slice() {
        [l] => (Some(1), Some(1), parse(l)),
        [f, l] => (parse(f), Some(1), parse(l)),
        [f, s, l] => (parse(f), parse(s), parse(l)),
        _ => return c.usage("usage: seq [first [step]] last").await,
    };
    let (first, step, last) = match (first, step, last) {
        (Some(f), Some(s), Some(l)) if s != 0 => (f, s, l),
        _ => {
            return c
                .fail("invalid integer argument (only integers are supported)")
                .await
        }
    };
    let w = if width {
        first.to_string().len().max(last.to_string().len())
    } else {
        0
    };
    let mut out = String::new();
    let mut v = first;
    let mut first_item = true;
    while (step > 0 && v <= last) || (step < 0 && v >= last) {
        if !first_item {
            out.push_str(&sep);
        }
        first_item = false;
        out.push_str(&format!("{v:0w$}"));
        if out.len() > 512 {
            c.out(&out).await?;
            out.clear();
        }
        v = match v.checked_add(step) {
            Some(n) => n,
            None => break,
        };
    }
    if !first_item {
        out.push('\n');
    }
    c.out(&out).await?;
    Ok(0)
}

pub(crate) async fn basename(c: &Cmd<'_>) -> CmdResult {
    let p = match c.args.get(1) {
        Some(p) => p,
        None => return c.usage("missing operand").await,
    };
    let mut b = path::basename(p);
    if b.is_empty() && p.starts_with('/') {
        b = "/";
    }
    if let Some(suffix) = c.args.get(2) {
        if b.len() > suffix.len() {
            b = b.strip_suffix(suffix.as_str()).unwrap_or(b);
        }
    }
    c.out(&format!("{b}\n")).await?;
    Ok(0)
}

pub(crate) async fn dirname(c: &Cmd<'_>) -> CmdResult {
    let p = match c.args.get(1) {
        Some(p) => p,
        None => return c.usage("missing operand").await,
    };
    let t = p.trim_end_matches('/');
    let d = if t.is_empty() && p.starts_with('/') {
        "/"
    } else {
        match t.rfind('/') {
            Some(0) => "/",
            Some(i) => t[..i].trim_end_matches('/'),
            None => ".",
        }
    };
    let d = if d.is_empty() { "/" } else { d };
    c.out(&format!("{d}\n")).await?;
    Ok(0)
}

pub(crate) async fn realpath(c: &Cmd<'_>) -> CmdResult {
    let o = match getopt(c.args, "femsLPqz", &[]) {
        Ok(o) => o,
        Err(m) => return c.usage(&m).await,
    };
    if o.args.is_empty() {
        return c.usage("missing operand").await;
    }
    let mut status = 0;
    for a in &o.args {
        let abs = c.path(a);
        if c.name() == "readlink" && !o.has('f') && !o.has('m') {
            // No symbolic links exist here.
            status = 1;
            continue;
        }
        if !o.has('m') && !c.vfs().exists(path::parent(&abs)).await {
            c.err(&format!("{}: {a}: No such file or directory\n", c.name()))
                .await;
            status = 1;
            continue;
        }
        c.out(&format!("{abs}\n")).await?;
    }
    Ok(status)
}

pub(crate) async fn yes(c: &Cmd<'_>) -> CmdResult {
    let mut line = if c.args.len() > 1 {
        c.args[1..].join(" ")
    } else {
        "y".to_string()
    };
    line.push('\n');
    // Batch lines to keep the per-write overhead low.
    let mut block = String::new();
    while block.len() + line.len() <= 256 {
        block.push_str(&line);
    }
    if block.is_empty() {
        block = line;
    }
    loop {
        c.out(&block).await?;
    }
}
