//! File commands: ls, cat, head, tail, wc, cp, mv, rm, mkdir, rmdir, touch,
//! stat, find, du, df, tee, chmod.
// Without the `extra` tier some commands of this file are not in the command table.
#![cfg_attr(not(feature = "extra"), allow(dead_code))]

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use vfs::{path, Error, FileType, Metadata, OpenFlags, SeekFrom};

use super::{civil_from_unix, copy_stream, human_size, opts, parse_size, Cmd, CmdResult, Stop};
use crate::glob;
use crate::io::{Io, Stream};
use crate::regex::{Flags, Regex};

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn mode_string(m: &Metadata) -> &'static str {
    match (m.kind, m.readonly) {
        (FileType::Dir, false) => "drwxr-xr-x",
        (FileType::Dir, true) => "dr-xr-xr-x",
        (FileType::File, false) => "-rw-r--r--",
        (FileType::File, true) => "-r--r--r--",
        (FileType::Device, false) => "crw-rw-rw-",
        (FileType::Device, true) => "cr--r--r--",
    }
}

fn mode_octal(m: &Metadata) -> &'static str {
    match (m.kind, m.readonly) {
        (FileType::Dir, false) => "755",
        (FileType::Dir, true) => "555",
        (FileType::File, false) => "644",
        (FileType::File, true) => "444",
        (FileType::Device, false) => "666",
        (FileType::Device, true) => "444",
    }
}

fn ls_time(mtime: u64, now: u64) -> String {
    let (y, mo, d, h, mi, _) = civil_from_unix(mtime);
    let recent = now != 0 && mtime <= now + 3600 && now.saturating_sub(mtime) < 180 * 86400;
    if recent {
        format!("{} {:>2} {:02}:{:02}", MONTHS[(mo - 1) as usize], d, h, mi)
    } else {
        format!("{} {:>2}  {}", MONTHS[(mo - 1) as usize], d, y)
    }
}

/// Read all names of a directory, bounded by the sort limit.
async fn read_names(c: &Cmd<'_>, abs: &str) -> Result<Vec<(String, Metadata)>, Error> {
    let limit = c.limits().sort_max;
    let mut d = c.vfs().read_dir(abs).await?;
    let mut out = Vec::new();
    let mut bytes = 0;
    while let Some(e) = d.next().await? {
        bytes += e.name.len() + 32;
        if bytes > limit {
            return Err(Error::FileTooBig);
        }
        out.push((e.name, e.meta));
    }
    Ok(out)
}

struct LsOpts {
    long: bool,
    all: bool,
    almost: bool,
    recursive: bool,
    human: bool,
    dir_only: bool,
    by_time: bool,
    by_size: bool,
    reverse: bool,
    classify: bool,
    now: u64,
}

fn ls_sort(o: &LsOpts, v: &mut [(String, Metadata)]) {
    if o.by_time {
        v.sort_by(|a, b| b.1.mtime.cmp(&a.1.mtime).then_with(|| a.0.cmp(&b.0)));
    } else if o.by_size {
        v.sort_by(|a, b| b.1.size.cmp(&a.1.size).then_with(|| a.0.cmp(&b.0)));
    } else {
        v.sort_by(|a, b| a.0.cmp(&b.0));
    }
    if o.reverse {
        v.reverse();
    }
}

async fn ls_print(
    c: &Cmd<'_>,
    o: &LsOpts,
    items: &[(String, Metadata)],
    total: bool,
) -> Result<(), Stop> {
    let mut out = String::new();
    if o.long {
        if total {
            let blocks: u64 = items.iter().map(|(_, m)| m.size.div_ceil(1024)).sum();
            if o.human {
                out.push_str(&format!("total {}\n", human_size(blocks * 1024)));
            } else {
                out.push_str(&format!("total {blocks}\n"));
            }
        }
        let sizes: Vec<String> = items
            .iter()
            .map(|(_, m)| {
                if o.human {
                    human_size(m.size)
                } else {
                    m.size.to_string()
                }
            })
            .collect();
        let w = sizes.iter().map(|s| s.len()).max().unwrap_or(1);
        for ((name, m), size) in items.iter().zip(&sizes) {
            let nlink = if m.is_dir() { 2 } else { 1 };
            out.push_str(&format!(
                "{} {} root root {:>w$} {} {}{}\n",
                mode_string(m),
                nlink,
                size,
                ls_time(m.mtime, o.now),
                name,
                if o.classify && m.is_dir() { "/" } else { "" },
            ));
            if out.len() > 512 {
                c.out(&out).await?;
                out.clear();
            }
        }
    } else {
        for (name, m) in items {
            out.push_str(name);
            if o.classify && m.is_dir() {
                out.push('/');
            }
            out.push('\n');
            if out.len() > 512 {
                c.out(&out).await?;
                out.clear();
            }
        }
    }
    c.out(&out).await?;
    Ok(())
}

pub(crate) async fn ls(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(
        c,
        "laA1RhdtSrFpCGgoNQbkmnqvxsiw:T:I:",
        &[
            "color",
            "color=",
            "all",
            "almost-all",
            "human-readable",
            "recursive",
            "directory",
            "classify",
            "reverse",
            "group-directories-first",
            "time-style="
        ]
    );
    let lo = LsOpts {
        long: o.has('l') || o.has('g') || o.has('o') || o.has('n') || c.name() == "ll",
        all: o.has('a') || o.has_long("all") || c.name() == "ll",
        almost: o.has('A') || o.has_long("almost-all"),
        recursive: o.has('R') || o.has_long("recursive"),
        human: o.has('h') || o.has_long("human-readable"),
        dir_only: o.has('d') || o.has_long("directory"),
        by_time: o.has('t'),
        by_size: o.has('S'),
        reverse: o.has('r') || o.has_long("reverse"),
        classify: o.has('F') || o.has('p') || o.has_long("classify"),
        now: c.sh.core.env.unix_time(),
    };
    let operands: Vec<String> = if o.args.is_empty() {
        alloc::vec![".".to_string()]
    } else {
        o.args.clone()
    };
    let mut status = 0;
    let mut files: Vec<(String, Metadata)> = Vec::new();
    let mut dirs: Vec<String> = Vec::new();
    let mut sorted_ops = operands.clone();
    sorted_ops.sort();
    for op in &sorted_ops {
        match c.vfs().stat(&c.path(op)).await {
            Ok(m) if m.is_dir() && !lo.dir_only => dirs.push(op.clone()),
            Ok(m) => files.push((op.clone(), m)),
            Err(e) => {
                c.err(&format!("ls: cannot access '{op}': {e}\n")).await;
                status = 2;
            }
        }
    }
    ls_sort(&lo, &mut files);
    ls_print(c, &lo, &files, false).await?;
    let mut first = files.is_empty();
    let headers = operands.len() > 1 || lo.recursive;
    // Depth-first over directories; `pending` is a stack of display paths.
    if lo.reverse && !lo.by_time && !lo.by_size {
        dirs.reverse();
    }
    let mut pending: Vec<String> = dirs.into_iter().rev().collect();
    while let Some(dir) = pending.pop() {
        let abs = c.path(&dir);
        let mut items = match read_names(c, &abs).await {
            Ok(v) => v,
            Err(e) => {
                c.err(&format!("ls: cannot open directory '{dir}': {e}\n"))
                    .await;
                status = 2;
                continue;
            }
        };
        if !(lo.all || lo.almost) {
            items.retain(|(n, _)| !n.starts_with('.'));
        }
        if lo.all {
            let me = c.vfs().stat(&abs).await.unwrap_or(Metadata::dir());
            let up = c
                .vfs()
                .stat(path::parent(&abs))
                .await
                .unwrap_or(Metadata::dir());
            items.push((".".to_string(), me));
            items.push(("..".to_string(), up));
        }
        ls_sort(&lo, &mut items);
        if headers {
            c.out(&format!("{}{dir}:\n", if first { "" } else { "\n" }))
                .await?;
        }
        first = false;
        ls_print(c, &lo, &items, true).await?;
        if lo.recursive {
            for (name, m) in items.iter().rev() {
                if m.is_dir() && name != "." && name != ".." {
                    pending.push(path::join(&dir, name));
                }
            }
        }
    }
    Ok(status)
}

pub(crate) async fn cat(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "nuv");
    let number = o.has('n');
    let inputs: Vec<String> = if o.args.is_empty() {
        alloc::vec!["-".to_string()]
    } else {
        o.args.clone()
    };
    let mut status = 0;
    let mut lineno = 0u64;
    for arg in &inputs {
        let src = match c.open_input(arg).await {
            Ok(s) => s,
            Err(e) => {
                c.err(&format!("cat: {arg}: {e}\n")).await;
                status = 1;
                continue;
            }
        };
        let r: Result<(), Stop> = async {
            if number {
                let mut lr = c.lines(src.clone());
                let mut line = Vec::new();
                while lr.read_line(&mut line).await? {
                    lineno += 1;
                    let mut out = format!("{lineno:>6}\t").into_bytes();
                    out.extend_from_slice(&line);
                    if lr.had_newline {
                        out.push(b'\n');
                    }
                    c.out_bytes(&out).await?;
                }
            } else {
                copy_stream(&src, &c.io.stdout).await?;
            }
            Ok(())
        }
        .await;
        match r {
            Ok(()) => {}
            Err(Stop::Io(crate::io::IoError::Fs(e))) => {
                c.err(&format!("cat: {arg}: {e}\n")).await;
                status = 1;
            }
            Err(e) => return Err(e),
        }
        if arg != "-" {
            let _ = src.close().await;
        }
    }
    Ok(status)
}

/// Rewrite `-5` / `+5` style arguments of head and tail into `-n 5` / `-n +5`.
fn normalize_count_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len() + 1);
    let mut is_value = false;
    for (i, a) in args.iter().enumerate() {
        let b = a.as_bytes();
        let numeric = b.len() > 1 && b[1..].iter().all(|d| d.is_ascii_digit());
        if i > 0 && !is_value && numeric && (b[0] == b'-' || b[0] == b'+') {
            out.push("-n".to_string());
            out.push(if b[0] == b'-' {
                a[1..].to_string()
            } else {
                a.clone()
            });
        } else {
            out.push(a.clone());
        }
        // The operand of -n / -c may itself look like `+5` or `-5`.
        is_value = !is_value && matches!(a.as_str(), "-n" | "-c" | "--lines" | "--bytes");
    }
    out
}

pub(crate) async fn head(c: &Cmd<'_>) -> CmdResult {
    let args = normalize_count_args(c.args);
    let c2 = Cmd {
        sh: c.sh,
        args: &args,
        io: c.io,
    };
    let o = opts!(
        c2,
        "n:c:qv",
        &["lines=", "bytes=", "quiet", "silent", "verbose"]
    );
    let bytes_mode = o.val('c').or(o.long_val("bytes"));
    let count_s = bytes_mode
        .or(o.val('n'))
        .or(o.long_val("lines"))
        .unwrap_or("10");
    if count_s.starts_with('-') {
        return c
            .fail("negative counts (all but the last N) are not supported")
            .await;
    }
    let count = match parse_size(count_s) {
        Some(n) => n,
        None => {
            return c
                .fail(&format!("invalid number of lines: '{count_s}'"))
                .await
        }
    };
    let inputs: Vec<String> = if o.args.is_empty() {
        alloc::vec!["-".to_string()]
    } else {
        o.args.clone()
    };
    let headers = (inputs.len() > 1 || o.has('v')) && !o.has('q') && !o.has_long("quiet");
    let mut status = 0;
    let mut buf = alloc::vec![0u8; 512];
    for (i, arg) in inputs.iter().enumerate() {
        let src = match c.open_input(arg).await {
            Ok(s) => s,
            Err(e) => {
                c.err(&format!("head: cannot open '{arg}' for reading: {e}\n"))
                    .await;
                status = 1;
                continue;
            }
        };
        if headers {
            let name = if arg == "-" { "standard input" } else { arg };
            c.out(&format!(
                "{}==> {name} <==\n",
                if i > 0 { "\n" } else { "" }
            ))
            .await?;
        }
        let mut left = count;
        while left > 0 {
            let n = match src.read(&mut buf).await {
                Ok(n) => n,
                Err(e) => {
                    c.err(&format!("head: error reading '{arg}': {e}\n")).await;
                    status = 1;
                    break;
                }
            };
            if n == 0 {
                break;
            }
            let take = if bytes_mode.is_some() {
                let t = (left.min(n as u64)) as usize;
                left -= t as u64;
                t
            } else {
                let mut t = n;
                for (k, b) in buf[..n].iter().enumerate() {
                    if *b == b'\n' {
                        left -= 1;
                        if left == 0 {
                            t = k + 1;
                            break;
                        }
                    }
                }
                t
            };
            c.out_bytes(&buf[..take]).await?;
        }
        if arg != "-" {
            let _ = src.close().await;
        }
    }
    Ok(status)
}

/// Offset at which the last `n` lines of a seekable file start.
async fn tail_offset(f: &vfs::File, n: u64) -> Result<u64, Error> {
    let size = f.seek(SeekFrom::End(0)).await?;
    if n == 0 {
        return Ok(size);
    }
    let mut buf = [0u8; 256];
    let mut pos = size;
    let mut newlines = 0u64;
    let mut first = true;
    while pos > 0 {
        let step = (pos.min(buf.len() as u64)) as usize;
        pos -= step as u64;
        f.seek(SeekFrom::Start(pos)).await?;
        let got = f.read_full(&mut buf[..step]).await?;
        for i in (0..got).rev() {
            if buf[i] == b'\n' {
                // The newline that ends the file does not start a line.
                if first && pos + i as u64 == size - 1 {
                    first = false;
                    continue;
                }
                newlines += 1;
                if newlines == n {
                    return Ok(pos + i as u64 + 1);
                }
            }
            first = false;
        }
    }
    Ok(0)
}

pub(crate) async fn tail(c: &Cmd<'_>) -> CmdResult {
    let args = normalize_count_args(c.args);
    let c2 = Cmd {
        sh: c.sh,
        args: &args,
        io: c.io,
    };
    let o = opts!(
        c2,
        "n:c:qvfF",
        &["lines=", "bytes=", "quiet", "silent", "verbose", "follow"]
    );
    if o.has('f') || o.has('F') || o.has_long("follow") {
        return c
            .fail(
                "-f is not supported (no streaming follow); run it again or read the file with cat",
            )
            .await;
    }
    let bytes_mode = o.val('c').or(o.long_val("bytes"));
    let count_s = bytes_mode
        .or(o.val('n'))
        .or(o.long_val("lines"))
        .unwrap_or("10");
    let from_start = count_s.starts_with('+');
    let count = match parse_size(count_s.trim_start_matches(['+', '-'])) {
        Some(n) => n,
        None => {
            return c
                .fail(&format!("invalid number of lines: '{count_s}'"))
                .await
        }
    };
    let inputs: Vec<String> = if o.args.is_empty() {
        alloc::vec!["-".to_string()]
    } else {
        o.args.clone()
    };
    let headers = (inputs.len() > 1 || o.has('v')) && !o.has('q') && !o.has_long("quiet");
    let mut status = 0;
    for (i, arg) in inputs.iter().enumerate() {
        let src = match c.open_input(arg).await {
            Ok(s) => s,
            Err(e) => {
                c.err(&format!("tail: cannot open '{arg}' for reading: {e}\n"))
                    .await;
                status = 1;
                continue;
            }
        };
        if headers {
            let name = if arg == "-" { "standard input" } else { arg };
            c.out(&format!(
                "{}==> {name} <==\n",
                if i > 0 { "\n" } else { "" }
            ))
            .await?;
        }
        if from_start {
            // Skip the first count-1 lines (or bytes), then copy.
            let mut skip = count.saturating_sub(1);
            let mut buf = alloc::vec![0u8; 512];
            loop {
                let n = src.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                let mut start = 0;
                if skip > 0 {
                    if bytes_mode.is_some() {
                        let s = skip.min(n as u64) as usize;
                        skip -= s as u64;
                        start = s;
                    } else {
                        start = n;
                        for (k, b) in buf[..n].iter().enumerate() {
                            if *b == b'\n' {
                                skip -= 1;
                                if skip == 0 {
                                    start = k + 1;
                                    break;
                                }
                            }
                        }
                    }
                }
                c.out_bytes(&buf[start..n]).await?;
            }
        } else {
            // Seekable files: find the start from the end without reading everything.
            let mut done = false;
            if let Some(f) = src.as_file() {
                let off = if bytes_mode.is_some() {
                    match f.seek(SeekFrom::End(0)).await {
                        Ok(size) => Ok(size.saturating_sub(count)),
                        Err(e) => Err(e),
                    }
                } else {
                    tail_offset(f, count).await
                };
                if let Ok(off) = off {
                    if f.seek(SeekFrom::Start(off)).await.is_ok() {
                        copy_stream(&src, &c.io.stdout).await?;
                        done = true;
                    }
                }
            }
            if !done {
                // A pipe: keep the tail in a bounded ring.
                let cap = c.limits().sort_max;
                let mut ring: VecDeque<u8> = VecDeque::new();
                let mut newlines = 0u64;
                let mut buf = alloc::vec![0u8; 512];
                loop {
                    let n = src.read(&mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    for &b in &buf[..n] {
                        ring.push_back(b);
                        if b == b'\n' {
                            newlines += 1;
                        }
                    }
                    if bytes_mode.is_some() {
                        while ring.len() as u64 > count {
                            ring.pop_front();
                        }
                    } else {
                        // Keep at most `count` lines (the last one may be partial).
                        loop {
                            let partial = ring.back().is_some_and(|b| *b != b'\n') as u64;
                            if (newlines + partial <= count && ring.len() <= cap) || ring.is_empty()
                            {
                                break;
                            }
                            // Drop the first line.
                            loop {
                                match ring.pop_front() {
                                    Some(b'\n') => {
                                        newlines -= 1;
                                        break;
                                    }
                                    Some(_) => {}
                                    None => break,
                                }
                            }
                        }
                    }
                }
                let (a, b) = ring.as_slices();
                c.out_bytes(a).await?;
                c.out_bytes(b).await?;
            }
        }
        if arg != "-" {
            let _ = src.close().await;
        }
    }
    Ok(status)
}

#[derive(Default, Clone, Copy)]
struct Counts {
    lines: u64,
    words: u64,
    chars: u64,
    bytes: u64,
}

pub(crate) async fn wc(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "lwcmL", &["lines", "words", "bytes", "chars"]);
    let (mut l, mut w, mut m, mut b) = (
        o.has('l') || o.has_long("lines"),
        o.has('w') || o.has_long("words"),
        o.has('m') || o.has_long("chars"),
        o.has('c') || o.has_long("bytes"),
    );
    if !(l || w || m || b) {
        l = true;
        w = true;
        b = true;
        m = false;
    }
    let ncols = l as usize + w as usize + m as usize + b as usize;
    let inputs: Vec<String> = if o.args.is_empty() {
        alloc::vec!["-".to_string()]
    } else {
        o.args.clone()
    };
    // Column width as GNU wc computes it.
    let mut width = 1;
    if !(ncols == 1 && inputs.len() == 1) {
        let mut total: u64 = 0;
        let mut all_regular = true;
        for a in &inputs {
            if a == "-" {
                // A redirected regular file has a known size.
                match c.io.stdin.as_file() {
                    Some(f) => match f.stat().await {
                        Ok(md) if md.kind == FileType::File => total += md.size,
                        _ => all_regular = false,
                    },
                    None => all_regular = false,
                }
                continue;
            }
            match c.vfs().stat(&c.path(a)).await {
                Ok(md) if md.kind == FileType::File => total += md.size,
                Ok(_) => all_regular = false,
                Err(_) => {}
            }
        }
        width = if all_regular {
            total.to_string().len()
        } else {
            7
        };
    }
    let fmt = |n: &Counts, name: &str| -> String {
        let mut s = String::new();
        for (on, v) in [(l, n.lines), (w, n.words), (m, n.chars), (b, n.bytes)] {
            if on {
                if !s.is_empty() {
                    s.push(' ');
                }
                s.push_str(&format!("{v:>width$}"));
            }
        }
        if !name.is_empty() {
            s.push(' ');
            s.push_str(name);
        }
        s.push('\n');
        s
    };
    let mut total = Counts::default();
    let mut status = 0;
    let mut buf = alloc::vec![0u8; 512];
    for arg in &inputs {
        let src = match c.open_input(arg).await {
            Ok(s) => s,
            Err(e) => {
                c.err(&format!("wc: {arg}: {e}\n")).await;
                status = 1;
                continue;
            }
        };
        let mut n = Counts::default();
        let mut in_word = false;
        let mut failed = false;
        loop {
            let k = match src.read(&mut buf).await {
                Ok(k) => k,
                Err(e) => {
                    c.err(&format!("wc: {arg}: {e}\n")).await;
                    status = 1;
                    failed = true;
                    break;
                }
            };
            if k == 0 {
                break;
            }
            n.bytes += k as u64;
            for &ch in &buf[..k] {
                if ch == b'\n' {
                    n.lines += 1;
                }
                if (ch & 0xC0) != 0x80 {
                    n.chars += 1;
                }
                let space = matches!(ch, b' ' | b'\n' | b'\t' | b'\r' | 0x0b | 0x0c);
                if space {
                    in_word = false;
                } else if !in_word {
                    in_word = true;
                    n.words += 1;
                }
            }
        }
        if arg != "-" {
            let _ = src.close().await;
        }
        if failed {
            continue;
        }
        total.lines += n.lines;
        total.words += n.words;
        total.chars += n.chars;
        total.bytes += n.bytes;
        c.out(&fmt(
            &n,
            if arg == "-" && o.args.is_empty() {
                ""
            } else {
                arg
            },
        ))
        .await?;
    }
    if inputs.len() > 1 {
        c.out(&fmt(&total, "total")).await?;
    }
    Ok(status)
}

/// Copy one file. Returns the error with the path it concerns.
async fn copy_file(c: &Cmd<'_>, src: &str, dst: &str) -> Result<(), (String, Error)> {
    let fsrc = c
        .vfs()
        .open(src, OpenFlags::READ)
        .await
        .map_err(|e| (src.to_string(), e))?;
    let fdst = match c.vfs().open(dst, OpenFlags::CREATE_TRUNC).await {
        Ok(f) => f,
        Err(e) => return Err((dst.to_string(), e)),
    };
    let mut buf = alloc::vec![0u8; 1024];
    loop {
        crate::io::coop().await;
        let n = fsrc
            .read(&mut buf)
            .await
            .map_err(|e| (src.to_string(), e))?;
        if n == 0 {
            break;
        }
        fdst.write_all(&buf[..n])
            .await
            .map_err(|e| (dst.to_string(), e))?;
    }
    let _ = fsrc.close().await;
    fdst.close().await.map_err(|e| (dst.to_string(), e))
}

/// Copy a file or (recursively) a directory tree. Errors are reported on
/// stderr with the command name; returns whether everything was copied.
async fn copy_tree(c: &Cmd<'_>, src: &str, dst: &str, recursive: bool) -> bool {
    let name = c.name();
    let m = match c.vfs().stat(src).await {
        Ok(m) => m,
        Err(e) => {
            c.err(&format!("{name}: cannot stat '{src}': {e}\n")).await;
            return false;
        }
    };
    if !m.is_dir() {
        return match copy_file(c, src, dst).await {
            Ok(()) => true,
            Err((p, e)) => {
                c.err(&format!("{name}: cannot copy to '{p}': {e}\n")).await;
                false
            }
        };
    }
    if !recursive {
        c.err(&format!(
            "{name}: -r not specified; omitting directory '{src}'\n"
        ))
        .await;
        return false;
    }
    if path::strip_prefix(dst, src).is_some() {
        c.err(&format!(
            "{name}: cannot copy a directory, '{src}', into itself, '{dst}'\n"
        ))
        .await;
        return false;
    }
    let mut ok = true;
    let mut stack: Vec<(String, String)> = alloc::vec![(src.to_string(), dst.to_string())];
    while let Some((s, d)) = stack.pop() {
        match c.vfs().mkdir(&d).await {
            Ok(()) | Err(Error::Exists) => {}
            Err(e) => {
                c.err(&format!("{name}: cannot create directory '{d}': {e}\n"))
                    .await;
                ok = false;
                continue;
            }
        }
        let mut dir = match c.vfs().read_dir(&s).await {
            Ok(x) => x,
            Err(e) => {
                c.err(&format!("{name}: cannot read directory '{s}': {e}\n"))
                    .await;
                ok = false;
                continue;
            }
        };
        loop {
            let e = match dir.next().await {
                Ok(Some(e)) => e,
                Ok(None) => break,
                Err(e) => {
                    c.err(&format!("{name}: cannot read directory '{s}': {e}\n"))
                        .await;
                    ok = false;
                    break;
                }
            };
            let (cs, cd) = (path::join(&s, &e.name), path::join(&d, &e.name));
            match e.meta.kind {
                FileType::Dir => stack.push((cs, cd)),
                FileType::File => {
                    if let Err((p, err)) = copy_file(c, &cs, &cd).await {
                        c.err(&format!("{name}: cannot copy to '{p}': {err}\n"))
                            .await;
                        ok = false;
                    }
                }
                FileType::Device => {
                    c.err(&format!("{name}: omitting device file '{cs}'\n"))
                        .await;
                }
            }
        }
    }
    ok
}

/// Resolve `src... dst` operands into `(source, destination)` pairs.
async fn copy_targets(c: &Cmd<'_>, args: &[String]) -> Result<Vec<(String, String)>, String> {
    if args.is_empty() {
        return Err("missing file operand".to_string());
    }
    if args.len() < 2 {
        return Err(format!(
            "missing destination file operand after '{}'",
            args[0]
        ));
    }
    let (srcs, dst) = args.split_at(args.len() - 1);
    let dst_abs = c.path(&dst[0]);
    let dst_is_dir = c.vfs().stat(&dst_abs).await.is_ok_and(|m| m.is_dir());
    if srcs.len() > 1 && !dst_is_dir {
        return Err(format!("target '{}': Not a directory", dst[0]));
    }
    let mut out = Vec::new();
    for s in srcs {
        let s_abs = c.path(s);
        let d = if dst_is_dir {
            path::join(&dst_abs, path::basename(&s_abs))
        } else {
            dst_abs.clone()
        };
        out.push((s_abs, d));
    }
    Ok(out)
}

pub(crate) async fn cp(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(
        c,
        "rRafvpnTuLPd",
        &[
            "recursive",
            "force",
            "verbose",
            "archive",
            "preserve",
            "no-clobber"
        ]
    );
    let recursive =
        o.has('r') || o.has('R') || o.has('a') || o.has_long("recursive") || o.has_long("archive");
    let pairs = match copy_targets(c, &o.args).await {
        Ok(p) => p,
        Err(m) => return c.fail(&m).await,
    };
    let mut status = 0;
    for (s, d) in pairs {
        if s == d {
            c.err(&format!("cp: '{s}' and '{d}' are the same file\n"))
                .await;
            status = 1;
            continue;
        }
        if (o.has('n') || o.has_long("no-clobber")) && c.vfs().exists(&d).await {
            continue;
        }
        if !copy_tree(c, &s, &d, recursive).await {
            status = 1;
        } else if o.has('v') || o.has_long("verbose") {
            c.out(&format!("'{s}' -> '{d}'\n")).await?;
        }
    }
    Ok(status)
}

pub(crate) async fn mv(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "fvnTiu", &["force", "verbose", "no-clobber"]);
    let pairs = match copy_targets(c, &o.args).await {
        Ok(p) => p,
        Err(m) => return c.fail(&m).await,
    };
    let mut status = 0;
    for (s, d) in pairs {
        if (o.has('n') || o.has_long("no-clobber")) && c.vfs().exists(&d).await {
            continue;
        }
        match c.vfs().rename(&s, &d).await {
            Ok(()) => {}
            Err(Error::CrossDevice) => {
                // Different filesystems: copy, then remove the source.
                if copy_tree(c, &s, &d, true).await {
                    if !remove_tree(c, &s, true, false).await {
                        status = 1;
                    }
                } else {
                    status = 1;
                }
            }
            Err(Error::Invalid) if path::strip_prefix(&d, &s).is_some() => {
                c.err(&format!(
                    "mv: cannot move '{s}' to a subdirectory of itself, '{d}'\n"
                ))
                .await;
                status = 1;
            }
            Err(e) => {
                let which = if matches!(e, Error::NotFound) && !c.vfs().exists(&s).await {
                    format!("cannot stat '{s}'")
                } else {
                    format!("cannot move '{s}' to '{d}'")
                };
                c.err(&format!("mv: {which}: {e}\n")).await;
                status = 1;
            }
        }
        if status == 0 && (o.has('v') || o.has_long("verbose")) {
            c.out(&format!("renamed '{s}' -> '{d}'\n")).await?;
        }
    }
    Ok(status)
}

/// Remove a file or directory tree. Returns whether everything was removed.
async fn remove_tree(c: &Cmd<'_>, abs: &str, recursive: bool, force: bool) -> bool {
    let name = c.name();
    let m = match c.vfs().stat(abs).await {
        Ok(m) => m,
        Err(Error::NotFound) if force => return true,
        Err(e) => {
            c.err(&format!("{name}: cannot remove '{abs}': {e}\n"))
                .await;
            return false;
        }
    };
    if !m.is_dir() {
        return match c.vfs().remove(abs).await {
            Ok(()) => true,
            Err(e) => {
                c.err(&format!("{name}: cannot remove '{abs}': {e}\n"))
                    .await;
                false
            }
        };
    }
    if !recursive {
        c.err(&format!("{name}: cannot remove '{abs}': Is a directory\n"))
            .await;
        return false;
    }
    // Post-order without recursion: each frame is a directory and the names
    // in it that could not be removed (so they are not retried forever).
    let mut ok = true;
    let mut stack: Vec<(String, Vec<String>)> = alloc::vec![(abs.to_string(), Vec::new())];
    loop {
        crate::io::coop().await;
        let (dir, skip) = match stack.last() {
            Some((d, s)) => (d.clone(), s.clone()),
            None => break,
        };
        // Re-open after every change: no iteration over a directory being modified.
        let next = match c.vfs().read_dir(&dir).await {
            Ok(mut d) => loop {
                match d.next().await {
                    Ok(Some(e)) if skip.contains(&e.name) => continue,
                    other => break other,
                }
            },
            Err(e) => Err(e),
        };
        match next {
            Ok(Some(e)) => {
                let child = path::join(&dir, &e.name);
                if e.meta.is_dir() {
                    stack.push((child, Vec::new()));
                } else if let Err(err) = c.vfs().remove(&child).await {
                    c.err(&format!("{name}: cannot remove '{child}': {err}\n"))
                        .await;
                    ok = false;
                    if let Some((_, s)) = stack.last_mut() {
                        s.push(e.name);
                    }
                }
            }
            other => {
                stack.pop();
                let r = match other {
                    Err(e) => Err(e),
                    // Children that could not be removed were already reported.
                    Ok(_) if !skip.is_empty() => Err(Error::NotEmpty),
                    Ok(_) => c.vfs().remove(&dir).await,
                };
                if let Err(err) = r {
                    if skip.is_empty() {
                        c.err(&format!("{name}: cannot remove '{dir}': {err}\n"))
                            .await;
                    }
                    ok = false;
                    if let Some((_, pskip)) = stack.last_mut() {
                        pskip.push(path::basename(&dir).to_string());
                    }
                }
            }
        }
    }
    ok
}

pub(crate) async fn rm(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(
        c,
        "rRfvdiI",
        &[
            "recursive",
            "force",
            "verbose",
            "dir",
            "no-preserve-root",
            "preserve-root"
        ]
    );
    let recursive = o.has('r') || o.has('R') || o.has_long("recursive");
    let force = o.has('f') || o.has_long("force");
    if o.args.is_empty() {
        if force {
            return Ok(0);
        }
        return c.usage("missing operand").await;
    }
    let mut status = 0;
    for a in &o.args {
        let abs = c.path(a);
        if abs == "/" {
            c.err("rm: it is dangerous to operate recursively on '/'\n")
                .await;
            status = 1;
            continue;
        }
        let is_dir = c.vfs().stat(&abs).await.is_ok_and(|m| m.is_dir());
        let ok = if is_dir && !recursive && o.has('d') {
            match c.vfs().remove(&abs).await {
                Ok(()) => true,
                Err(e) => {
                    c.err(&format!("rm: cannot remove '{a}': {e}\n")).await;
                    false
                }
            }
        } else {
            remove_tree_named(c, a, &abs, recursive, force).await
        };
        if !ok {
            status = 1;
        } else if o.has('v') || o.has_long("verbose") {
            c.out(&format!("removed '{a}'\n")).await?;
        }
    }
    Ok(status)
}

/// `remove_tree` with top-level messages that use the operand as typed.
async fn remove_tree_named(
    c: &Cmd<'_>,
    shown: &str,
    abs: &str,
    recursive: bool,
    force: bool,
) -> bool {
    match c.vfs().stat(abs).await {
        Err(Error::NotFound) if force => true,
        Err(e) => {
            c.err(&format!("rm: cannot remove '{shown}': {e}\n")).await;
            false
        }
        Ok(m) if m.is_dir() && !recursive => {
            c.err(&format!("rm: cannot remove '{shown}': Is a directory\n"))
                .await;
            false
        }
        Ok(m) if !m.is_dir() => match c.vfs().remove(abs).await {
            Ok(()) => true,
            Err(e) => {
                c.err(&format!("rm: cannot remove '{shown}': {e}\n")).await;
                false
            }
        },
        Ok(_) => remove_tree(c, abs, recursive, force).await,
    }
}

pub(crate) async fn mkdir(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "pvm:", &["parents", "verbose", "mode="]);
    if o.args.is_empty() {
        return c.usage("missing operand").await;
    }
    let parents = o.has('p') || o.has_long("parents");
    let mut status = 0;
    for a in &o.args {
        let abs = c.path(a);
        let r = if parents {
            c.vfs().mkdir_all(&abs).await
        } else {
            c.vfs().mkdir(&abs).await
        };
        match r {
            Ok(()) => {
                if o.has('v') || o.has_long("verbose") {
                    c.out(&format!("mkdir: created directory '{a}'\n")).await?;
                }
            }
            Err(e) => {
                c.err(&format!("mkdir: cannot create directory '{a}': {e}\n"))
                    .await;
                status = 1;
            }
        }
    }
    Ok(status)
}

pub(crate) async fn rmdir(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "pv", &["parents", "ignore-fail-on-non-empty", "verbose"]);
    if o.args.is_empty() {
        return c.usage("missing operand").await;
    }
    let mut status = 0;
    for a in &o.args {
        let mut abs = c.path(a);
        let mut shown = a.trim_end_matches('/').to_string();
        loop {
            let r = match c.vfs().stat(&abs).await {
                Ok(m) if !m.is_dir() => Err(Error::NotDir),
                Ok(_) => c.vfs().remove(&abs).await,
                Err(e) => Err(e),
            };
            if let Err(e) = r {
                if !(e == Error::NotEmpty && o.has_long("ignore-fail-on-non-empty")) {
                    c.err(&format!("rmdir: failed to remove '{shown}': {e}\n"))
                        .await;
                    status = 1;
                }
                break;
            }
            // -p: continue with the parents as typed.
            if !(o.has('p') || o.has_long("parents")) {
                break;
            }
            match shown.rfind('/') {
                Some(i) if i > 0 => shown.truncate(i),
                _ => break,
            }
            abs = path::parent(&abs).to_string();
        }
    }
    Ok(status)
}

pub(crate) async fn touch(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "camd:t:r:", &["no-create", "date=", "reference="]);
    if o.args.is_empty() {
        return c.usage("missing file operand").await;
    }
    let now = c.sh.core.env.unix_time();
    let mut status = 0;
    for a in &o.args {
        let abs = c.path(a);
        match c.vfs().stat(&abs).await {
            Ok(_) => {
                // Not every filesystem stores times; that is not an error.
                let _ = c.vfs().set_mtime(&abs, now).await;
            }
            Err(Error::NotFound) => {
                if o.has('c') || o.has_long("no-create") {
                    continue;
                }
                match c
                    .vfs()
                    .open(&abs, OpenFlags::WRITE | OpenFlags::CREATE)
                    .await
                {
                    Ok(f) => {
                        let _ = f.close().await;
                    }
                    Err(e) => {
                        c.err(&format!("touch: cannot touch '{a}': {e}\n")).await;
                        status = 1;
                    }
                }
            }
            Err(e) => {
                c.err(&format!("touch: cannot touch '{a}': {e}\n")).await;
                status = 1;
            }
        }
    }
    Ok(status)
}

fn type_name(m: &Metadata) -> &'static str {
    match m.kind {
        FileType::Dir => "directory",
        FileType::File if m.size == 0 => "regular empty file",
        FileType::File => "regular file",
        FileType::Device => "character special file",
    }
}

fn full_time(mtime: u64) -> String {
    let (y, mo, d, h, mi, s) = civil_from_unix(mtime);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.000000000 +0000")
}

pub(crate) async fn stat(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "c:Ltf", &["format=", "printf=", "terse", "dereference"]);
    if o.args.is_empty() {
        return c.usage("missing operand").await;
    }
    let format_s = o.val('c').or(o.long_val("format"));
    let printf_s = o.long_val("printf");
    let mut status = 0;
    for a in &o.args {
        let abs = c.path(a);
        let m = match c.vfs().stat(&abs).await {
            Ok(m) => m,
            Err(e) => {
                c.err(&format!("stat: cannot statx '{a}': {e}\n")).await;
                status = 1;
                continue;
            }
        };
        let mut out = String::new();
        match format_s.or(printf_s) {
            Some(f) => {
                let mut chars = f.chars().peekable();
                while let Some(ch) = chars.next() {
                    if ch == '\\' && printf_s.is_some() {
                        match chars.next() {
                            Some('n') => out.push('\n'),
                            Some('t') => out.push('\t'),
                            Some(o2) => out.push(o2),
                            None => out.push('\\'),
                        }
                        continue;
                    }
                    if ch != '%' {
                        out.push(ch);
                        continue;
                    }
                    match chars.next() {
                        Some('n') => out.push_str(a),
                        Some('N') => out.push_str(&format!("'{a}'")),
                        Some('s') => out.push_str(&m.size.to_string()),
                        Some('F') => out.push_str(type_name(&m)),
                        Some('Y') | Some('X') | Some('Z') | Some('W') => {
                            out.push_str(&m.mtime.to_string())
                        }
                        Some('y') | Some('x') | Some('z') | Some('w') => {
                            out.push_str(&full_time(m.mtime))
                        }
                        Some('a') => out.push_str(mode_octal(&m)),
                        Some('A') => out.push_str(mode_string(&m)),
                        Some('U') | Some('G') => out.push_str("root"),
                        Some('u') | Some('g') => out.push('0'),
                        Some('h') => out.push('1'),
                        Some('i') => out.push('0'),
                        Some('b') => out.push_str(&m.size.div_ceil(512).to_string()),
                        Some('B') => out.push_str("512"),
                        Some('o') => out.push_str("4096"),
                        Some('%') => out.push('%'),
                        Some(other) => {
                            out.push('%');
                            out.push(other);
                        }
                        None => out.push('%'),
                    }
                }
                if printf_s.is_none() {
                    out.push('\n');
                }
            }
            None => {
                out.push_str(&format!(
                    "  File: {a}\n  Size: {:<15} Type: {}\nAccess: ({:0>4}/{})  Uid: (0/root)  Gid: (0/root)\nModify: {}\n",
                    m.size,
                    type_name(&m),
                    mode_octal(&m),
                    mode_string(&m),
                    full_time(m.mtime),
                ));
            }
        }
        c.out(&out).await?;
    }
    Ok(status)
}

// ---- find ---------------------------------------------------------------

enum Expr {
    True,
    Name(String, bool),
    Path(String, bool),
    Regex(Box<Regex>),
    Type(char),
    Size(i8, u64, u64),
    Empty,
    Newer(u64),
    MTime(i8, u64, u64),
    MaxDepth,
    Print(bool),
    Delete,
    Prune,
    Quit,
    Exec(Vec<String>, bool),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
}

struct FindParser<'a> {
    args: &'a [String],
    pos: usize,
    has_action: bool,
    maxdepth: usize,
    mindepth: usize,
    depth_first: bool,
    newer_paths: Vec<(usize, String)>,
    depth: u32,
    nodes: u32,
}

/// `[+-]N` with an optional unit: returns (sign, value).
fn parse_cmp(s: &str) -> Option<(i8, &str)> {
    if let Some(r) = s.strip_prefix('+') {
        Some((1, r))
    } else if let Some(r) = s.strip_prefix('-') {
        Some((-1, r))
    } else {
        Some((0, s))
    }
}

impl FindParser<'_> {
    fn peek(&self) -> Option<&str> {
        self.args.get(self.pos).map(|s| s.as_str())
    }

    fn arg(&mut self, op: &str) -> Result<String, String> {
        self.pos += 1;
        match self.args.get(self.pos - 1) {
            Some(a) => Ok(a.clone()),
            None => Err(format!("missing argument to `{op}'")),
        }
    }

    fn or(&mut self) -> Result<Expr, String> {
        self.depth += 1;
        if self.depth > 24 {
            return Err("expression nested too deeply".to_string());
        }
        let mut e = self.and()?;
        while matches!(self.peek(), Some("-o") | Some("-or")) {
            self.pos += 1;
            let r = self.and()?;
            e = Expr::Or(Box::new(e), Box::new(r));
        }
        self.depth -= 1;
        Ok(e)
    }

    fn and(&mut self) -> Result<Expr, String> {
        let mut e = self.not()?;
        loop {
            match self.peek() {
                None | Some("-o") | Some("-or") | Some(")") => break,
                Some("-a") | Some("-and") => self.pos += 1,
                _ => {}
            }
            let r = self.not()?;
            e = Expr::And(Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn not(&mut self) -> Result<Expr, String> {
        if matches!(self.peek(), Some("!") | Some("-not")) {
            self.pos += 1;
            self.depth += 1;
            if self.depth > 24 {
                return Err("expression nested too deeply".to_string());
            }
            let e = self.not()?;
            self.depth -= 1;
            return Ok(Expr::Not(Box::new(e)));
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr, String> {
        self.nodes += 1;
        if self.nodes > 48 {
            return Err("expression too complex (more than 48 tests)".to_string());
        }
        let op = match self.peek() {
            Some(o) => o.to_string(),
            None => return Err("expected an expression".to_string()),
        };
        self.pos += 1;
        Ok(match op.as_str() {
            "(" => {
                let e = self.or()?;
                if self.peek() != Some(")") {
                    return Err("missing ')'".to_string());
                }
                self.pos += 1;
                e
            }
            "-name" => Expr::Name(self.arg(&op)?, false),
            "-iname" => Expr::Name(self.arg(&op)?, true),
            "-path" | "-wholename" => Expr::Path(self.arg(&op)?, false),
            "-ipath" => Expr::Path(self.arg(&op)?, true),
            "-regex" | "-iregex" => {
                let pat = self.arg(&op)?;
                let re = Regex::new(
                    &format!("^({pat})$"),
                    Flags {
                        extended: true,
                        icase: op == "-iregex",
                    },
                )
                .map_err(|e| crate::regex::describe(&e))?;
                Expr::Regex(Box::new(re))
            }
            "-type" => {
                let t = self.arg(&op)?;
                match t.as_str() {
                    "f" | "d" | "c" | "l" | "b" | "p" | "s" => {
                        Expr::Type(t.chars().next().unwrap_or('f'))
                    }
                    _ => return Err(format!("unknown argument to -type: {t}")),
                }
            }
            "-size" => {
                let a = self.arg(&op)?;
                let (sign, rest) = parse_cmp(&a).ok_or("invalid -size")?;
                let (num, unit) = match rest.chars().last() {
                    Some('c') => (&rest[..rest.len() - 1], 1),
                    Some('w') => (&rest[..rest.len() - 1], 2),
                    Some('b') => (&rest[..rest.len() - 1], 512),
                    Some('k') => (&rest[..rest.len() - 1], 1024),
                    Some('M') => (&rest[..rest.len() - 1], 1024 * 1024),
                    Some('G') => (&rest[..rest.len() - 1], 1024 * 1024 * 1024),
                    _ => (rest, 512),
                };
                let n: u64 = num
                    .parse()
                    .map_err(|_| format!("invalid argument `{a}' to `-size'"))?;
                Expr::Size(sign, n, unit)
            }
            "-empty" => Expr::Empty,
            "-newer" => {
                let p = self.arg(&op)?;
                self.newer_paths.push((self.pos, p));
                Expr::Newer(0)
            }
            "-mtime" | "-mmin" => {
                let a = self.arg(&op)?;
                let (sign, rest) = parse_cmp(&a).ok_or("invalid number")?;
                let n: u64 = rest
                    .parse()
                    .map_err(|_| format!("invalid argument `{a}' to `{op}'"))?;
                Expr::MTime(sign, n, if op == "-mtime" { 86400 } else { 60 })
            }
            "-maxdepth" => {
                let a = self.arg(&op)?;
                self.maxdepth = a
                    .parse()
                    .map_err(|_| format!("invalid argument `{a}' to `-maxdepth'"))?;
                Expr::MaxDepth
            }
            "-mindepth" => {
                let a = self.arg(&op)?;
                self.mindepth = a
                    .parse()
                    .map_err(|_| format!("invalid argument `{a}' to `-mindepth'"))?;
                Expr::MaxDepth
            }
            "-depth" => {
                self.depth_first = true;
                Expr::True
            }
            "-print" => {
                self.has_action = true;
                Expr::Print(false)
            }
            "-print0" => {
                self.has_action = true;
                Expr::Print(true)
            }
            "-delete" => {
                self.has_action = true;
                self.depth_first = true;
                Expr::Delete
            }
            "-prune" => Expr::Prune,
            "-quit" => Expr::Quit,
            "-exec" | "-execdir" | "-ok" => {
                self.has_action = true;
                let mut argv = Vec::new();
                loop {
                    match self.args.get(self.pos).map(|s| s.as_str()) {
                        None => return Err("missing argument to `-exec'".to_string()),
                        Some(";") => {
                            self.pos += 1;
                            break Expr::Exec(argv, false);
                        }
                        Some("+") if argv.last().map(|s: &String| s.as_str()) == Some("{}") => {
                            self.pos += 1;
                            argv.pop();
                            break Expr::Exec(argv, true);
                        }
                        Some(a) => {
                            argv.push(a.to_string());
                            self.pos += 1;
                        }
                    }
                }
            }
            "-true" | "-follow" | "-xdev" | "-mount" | "-noleaf" => Expr::True,
            "-false" => Expr::Not(Box::new(Expr::True)),
            other => return Err(format!("unknown predicate `{other}'")),
        })
    }
}

struct FindRun<'a, 'b> {
    c: &'a Cmd<'b>,
    now: u64,
    prune: bool,
    quit: bool,
    status: i32,
    batch: Vec<(usize, String)>,
    out: String,
}

impl FindRun<'_, '_> {
    /// Evaluate the expression for one entry. `id` numbers the `-exec +`
    /// nodes so their arguments can be batched.
    fn eval<'s>(
        &'s mut self,
        e: &'s Expr,
        shown: &'s str,
        abs: &'s str,
        m: &'s Metadata,
        id: &'s mut usize,
    ) -> crate::interp::LocalFut<'s, Result<bool, Stop>> {
        Box::pin(async move {
            Ok(match e {
                Expr::True | Expr::MaxDepth => true,
                Expr::Name(p, icase) => {
                    let base = path::basename(shown);
                    let base = if base.is_empty() { shown } else { base };
                    glob::glob_match_opts(p, base, *icase)
                }
                Expr::Path(p, icase) => glob::glob_match_opts(p, shown, *icase),
                Expr::Regex(re) => re.is_match(shown.as_bytes()),
                Expr::Type(t) => match t {
                    'f' => m.kind == FileType::File,
                    'd' => m.kind == FileType::Dir,
                    'c' => m.kind == FileType::Device,
                    _ => false,
                },
                Expr::Size(sign, n, unit) => {
                    let units = m.size.div_ceil(*unit);
                    match sign {
                        1 => units > *n,
                        -1 => units < *n,
                        _ => units == *n,
                    }
                }
                Expr::Empty => match m.kind {
                    FileType::File => m.size == 0,
                    FileType::Dir => match self.c.vfs().read_dir(abs).await {
                        Ok(mut d) => matches!(d.next().await, Ok(None)),
                        Err(_) => false,
                    },
                    FileType::Device => false,
                },
                Expr::Newer(t) => m.mtime > *t,
                Expr::MTime(sign, n, unit) => {
                    let age = self.now.saturating_sub(m.mtime) / unit;
                    match sign {
                        1 => age > *n,
                        -1 => age < *n,
                        _ => age == *n,
                    }
                }
                Expr::Print(nul) => {
                    self.out.push_str(shown);
                    self.out.push(if *nul { '\0' } else { '\n' });
                    if self.out.len() > 512 {
                        self.c.out(&self.out).await?;
                        self.out.clear();
                    }
                    true
                }
                Expr::Delete => match self.c.vfs().remove(abs).await {
                    Ok(()) => true,
                    Err(err) => {
                        self.c
                            .err(&format!("find: cannot delete '{shown}': {err}\n"))
                            .await;
                        self.status = 1;
                        false
                    }
                },
                Expr::Prune => {
                    self.prune = true;
                    true
                }
                Expr::Quit => {
                    self.quit = true;
                    true
                }
                Expr::Exec(argv, plus) => {
                    *id += 1;
                    if *plus {
                        self.batch.push((*id, shown.to_string()));
                        true
                    } else {
                        self.c.out(&self.out).await?;
                        self.out.clear();
                        let args: Vec<String> =
                            argv.iter().map(|a| a.replace("{}", shown)).collect();
                        let io = Io {
                            stdin: Stream::Null,
                            stdout: self.c.io.stdout.clone(),
                            stderr: self.c.io.stderr.clone(),
                        };
                        self.c.sh.run_argv(&args, &io).await? == 0
                    }
                }
                Expr::Not(x) => !self.eval(x, shown, abs, m, id).await?,
                Expr::And(a, b) => {
                    self.eval(a, shown, abs, m, id).await?
                        && self.eval(b, shown, abs, m, id).await?
                }
                Expr::Or(a, b) => {
                    self.eval(a, shown, abs, m, id).await?
                        || self.eval(b, shown, abs, m, id).await?
                }
            })
        })
    }
}

fn collect_exec_plus<'e>(e: &'e Expr, id: &mut usize, out: &mut Vec<(usize, &'e Vec<String>)>) {
    match e {
        Expr::Exec(argv, plus) => {
            *id += 1;
            if *plus {
                out.push((*id, argv));
            }
        }
        Expr::Not(x) => collect_exec_plus(x, id, out),
        Expr::And(a, b) | Expr::Or(a, b) => {
            collect_exec_plus(a, id, out);
            collect_exec_plus(b, id, out);
        }
        _ => {}
    }
}

fn set_newer(e: &mut Expr, times: &mut core::slice::Iter<'_, u64>) {
    match e {
        Expr::Newer(t) => *t = times.next().copied().unwrap_or(0),
        Expr::Not(x) => set_newer(x, times),
        Expr::And(a, b) | Expr::Or(a, b) => {
            set_newer(a, times);
            set_newer(b, times);
        }
        _ => {}
    }
}

pub(crate) async fn find(c: &Cmd<'_>) -> CmdResult {
    let args = &c.args[1..];
    let mut i = 0;
    let mut roots: Vec<String> = Vec::new();
    while i < args.len() {
        let a = args[i].as_str();
        if matches!(a, "-H" | "-L" | "-P") {
            i += 1;
            continue;
        }
        if a.starts_with('-') || a == "(" || a == "!" {
            break;
        }
        roots.push(a.to_string());
        i += 1;
    }
    if roots.is_empty() {
        roots.push(".".to_string());
    }
    let mut p = FindParser {
        args: &args[i..],
        pos: 0,
        has_action: false,
        maxdepth: usize::MAX,
        mindepth: 0,
        depth_first: false,
        newer_paths: Vec::new(),
        depth: 0,
        nodes: 0,
    };
    let mut expr = if p.args.is_empty() {
        Expr::True
    } else {
        match p.or() {
            Ok(e) if p.pos >= p.args.len() => e,
            Ok(_) => return c.fail(&format!("unexpected '{}'", p.args[p.pos])).await,
            Err(m) => return c.fail(&m).await,
        }
    };
    // Resolve -newer reference times.
    let mut times = Vec::new();
    for (_, np) in &p.newer_paths {
        match c.vfs().stat(&c.path(np)).await {
            Ok(m) => times.push(m.mtime),
            Err(e) => return c.fail(&format!("'{np}': {e}")).await,
        }
    }
    set_newer(&mut expr, &mut times.iter());
    if !p.has_action {
        expr = Expr::And(Box::new(expr), Box::new(Expr::Print(false)));
    }
    let (maxdepth, mindepth, depth_first) = (p.maxdepth, p.mindepth, p.depth_first);
    let mut run = FindRun {
        c,
        now: c.sh.core.env.unix_time(),
        prune: false,
        quit: false,
        status: 0,
        batch: Vec::new(),
        out: String::new(),
    };
    // Frames: (display path, absolute path, metadata, sorted child names, next index).
    struct Frame {
        shown: String,
        abs: String,
        meta: Metadata,
        names: Vec<(String, Metadata)>,
        idx: usize,
    }
    'roots: for root in &roots {
        let abs = c.path(root);
        let meta = match c.vfs().stat(&abs).await {
            Ok(m) => m,
            Err(e) => {
                run.c.out(&run.out).await?;
                run.out.clear();
                c.err(&format!("find: '{root}': {e}\n")).await;
                run.status = 1;
                continue;
            }
        };
        let mut stack: Vec<Frame> = Vec::new();
        // Visit the root, then walk.
        let mut pending = Some((root.clone(), abs, meta));
        loop {
            crate::io::coop().await;
            if let Some((shown, abs, meta)) = pending.take() {
                let depth = stack.len();
                run.prune = false;
                if !depth_first && depth >= mindepth {
                    let mut id = 0;
                    run.eval(&expr, &shown, &abs, &meta, &mut id).await?;
                    if run.quit {
                        break 'roots;
                    }
                }
                if meta.is_dir() && depth < maxdepth && !run.prune {
                    let mut names = match read_names(c, &abs).await {
                        Ok(n) => n,
                        Err(e) => {
                            run.c.out(&run.out).await?;
                            run.out.clear();
                            c.err(&format!("find: '{shown}': {e}\n")).await;
                            run.status = 1;
                            Vec::new()
                        }
                    };
                    names.sort_by(|a, b| a.0.cmp(&b.0));
                    stack.push(Frame {
                        shown,
                        abs,
                        meta,
                        names,
                        idx: 0,
                    });
                } else if depth_first && depth >= mindepth {
                    let mut id = 0;
                    run.eval(&expr, &shown, &abs, &meta, &mut id).await?;
                    if run.quit {
                        break 'roots;
                    }
                }
                continue;
            }
            let top = match stack.last_mut() {
                Some(t) => t,
                None => break,
            };
            if top.idx < top.names.len() {
                let (name, m) = top.names[top.idx].clone();
                top.idx += 1;
                pending = Some((
                    path::join(&top.shown, &name),
                    path::join(&top.abs, &name),
                    m,
                ));
            } else {
                let f = match stack.pop() {
                    Some(f) => f,
                    None => break,
                };
                if depth_first && stack.len() >= mindepth {
                    let mut id = 0;
                    run.eval(&expr, &f.shown, &f.abs, &f.meta, &mut id).await?;
                    if run.quit {
                        break 'roots;
                    }
                }
            }
        }
    }
    c.out(&run.out).await?;
    // Run the batched `-exec ... {} +` commands.
    let mut plus = Vec::new();
    let mut id = 0;
    collect_exec_plus(&expr, &mut id, &mut plus);
    for (eid, argv) in plus {
        let paths: Vec<String> = run
            .batch
            .iter()
            .filter(|(i, _)| *i == eid)
            .map(|(_, p)| p.clone())
            .collect();
        if paths.is_empty() {
            continue;
        }
        let io = Io {
            stdin: Stream::Null,
            stdout: c.io.stdout.clone(),
            stderr: c.io.stderr.clone(),
        };
        for chunk in paths.chunks(256) {
            let mut args = argv.clone();
            args.extend(chunk.iter().cloned());
            if c.sh.run_argv(&args, &io).await? != 0 {
                run.status = 1;
            }
        }
    }
    Ok(run.status)
}

pub(crate) async fn du(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(
        c,
        "shakbcd:mx",
        &[
            "max-depth=",
            "summarize",
            "human-readable",
            "all",
            "bytes",
            "total",
            "apparent-size"
        ]
    );
    let summarize = o.has('s') || o.has_long("summarize");
    let human = o.has('h') || o.has_long("human-readable");
    let all = o.has('a') || o.has_long("all");
    let bytes = o.has('b') || o.has_long("bytes");
    let maxdepth: usize = match o.val('d').or(o.long_val("max-depth")) {
        Some(d) => match d.parse() {
            Ok(n) => n,
            Err(_) => return c.fail(&format!("invalid maximum depth '{d}'")).await,
        },
        None => usize::MAX,
    };
    let roots: Vec<String> = if o.args.is_empty() {
        alloc::vec![".".to_string()]
    } else {
        o.args.clone()
    };
    let unit = if o.has('m') { 1024 * 1024 } else { 1024 };
    let show = |n: u64| -> String {
        if human {
            human_size(n)
        } else if bytes {
            n.to_string()
        } else {
            n.div_ceil(unit).to_string()
        }
    };
    struct Frame {
        shown: String,
        abs: String,
        names: Vec<(String, Metadata)>,
        idx: usize,
        total: u64,
    }
    let mut status = 0;
    let mut grand = 0u64;
    for root in &roots {
        let abs = c.path(root);
        let m = match c.vfs().stat(&abs).await {
            Ok(m) => m,
            Err(e) => {
                c.err(&format!("du: cannot access '{root}': {e}\n")).await;
                status = 1;
                continue;
            }
        };
        if !m.is_dir() {
            grand += m.size;
            c.out(&format!("{}\t{root}\n", show(m.size))).await?;
            continue;
        }
        let mut stack: Vec<Frame> = Vec::new();
        let mut names = read_names(c, &abs).await.unwrap_or_default();
        names.sort_by(|a, b| a.0.cmp(&b.0));
        stack.push(Frame {
            shown: root.clone(),
            abs,
            names,
            idx: 0,
            total: 0,
        });
        while let Some(top) = stack.last_mut() {
            crate::io::coop().await;
            if top.idx < top.names.len() {
                let (name, m) = top.names[top.idx].clone();
                top.idx += 1;
                let (shown, abs) = (path::join(&top.shown, &name), path::join(&top.abs, &name));
                match m.kind {
                    FileType::Dir => {
                        let mut names = match read_names(c, &abs).await {
                            Ok(n) => n,
                            Err(e) => {
                                c.err(&format!("du: cannot read directory '{shown}': {e}\n"))
                                    .await;
                                status = 1;
                                Vec::new()
                            }
                        };
                        names.sort_by(|a, b| a.0.cmp(&b.0));
                        stack.push(Frame {
                            shown,
                            abs,
                            names,
                            idx: 0,
                            total: 0,
                        });
                    }
                    FileType::File => {
                        top.total += m.size;
                        if all && !summarize && stack.len() <= maxdepth {
                            c.out(&format!("{}\t{shown}\n", show(m.size))).await?;
                        }
                    }
                    FileType::Device => {}
                }
            } else {
                let f = match stack.pop() {
                    Some(f) => f,
                    None => break,
                };
                let depth = stack.len();
                if (summarize && depth == 0) || (!summarize && depth <= maxdepth) {
                    c.out(&format!("{}\t{}\n", show(f.total), f.shown)).await?;
                }
                match stack.last_mut() {
                    Some(parent) => parent.total += f.total,
                    None => grand += f.total,
                }
            }
        }
    }
    if o.has('c') || o.has_long("total") {
        c.out(&format!("{}\ttotal\n", show(grand))).await?;
    }
    Ok(status)
}

pub(crate) async fn df(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "hkmTPia", &["human-readable", "all"]);
    let human = o.has('h') || o.has_long("human-readable");
    let mut mounts = Vec::new();
    if o.args.is_empty() {
        for m in c.vfs().mounts() {
            mounts.push(m.path);
        }
    } else {
        for a in &o.args {
            let abs = c.path(a);
            if !c.vfs().exists(&abs).await {
                return c.fail(&format!("{a}: No such file or directory")).await;
            }
            mounts.push(c.vfs().mount_of(&abs));
        }
    }
    let mut out = if human {
        format!(
            "{:<12} {:>6} {:>6} {:>6} {:>4} {}\n",
            "Filesystem", "Size", "Used", "Avail", "Use%", "Mounted on"
        )
    } else {
        format!(
            "{:<12} {:>10} {:>10} {:>10} {:>4} {}\n",
            "Filesystem", "1K-blocks", "Used", "Available", "Use%", "Mounted on"
        )
    };
    for m in mounts {
        let (st, info) = match c.vfs().statvfs(&m).await {
            Ok(x) => x,
            Err(_) => continue,
        };
        let used = st.total_bytes.saturating_sub(st.free_bytes);
        let pct = if st.total_bytes == 0 {
            "-".to_string()
        } else {
            format!("{}%", (used * 100).div_ceil(st.total_bytes))
        };
        if human {
            out.push_str(&format!(
                "{:<12} {:>6} {:>6} {:>6} {:>4} {}\n",
                info.fs_name,
                human_size(st.total_bytes),
                human_size(used),
                human_size(st.free_bytes),
                pct,
                info.path
            ));
        } else {
            out.push_str(&format!(
                "{:<12} {:>10} {:>10} {:>10} {:>4} {}\n",
                info.fs_name,
                st.total_bytes / 1024,
                used.div_ceil(1024),
                st.free_bytes / 1024,
                pct,
                info.path
            ));
        }
    }
    c.out(&out).await?;
    Ok(0)
}

pub(crate) async fn tee(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "ai", &["append"]);
    let flags = if o.has('a') || o.has_long("append") {
        OpenFlags::CREATE_APPEND
    } else {
        OpenFlags::CREATE_TRUNC
    };
    let mut status = 0;
    let mut files = Vec::new();
    for a in &o.args {
        match c.vfs().open(&c.path(a), flags).await {
            Ok(f) => files.push((a.clone(), Stream::File(Rc::new(f)), true)),
            Err(e) => {
                c.err(&format!("tee: {a}: {e}\n")).await;
                status = 1;
            }
        }
    }
    let mut buf = alloc::vec![0u8; 512];
    let mut stdout_ok = true;
    loop {
        let n = c.io.stdin.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        if stdout_ok && c.io.stdout.write_all(&buf[..n]).await.is_err() {
            stdout_ok = false;
        }
        for (name, f, ok) in files.iter_mut() {
            if *ok {
                if let Err(e) = f.write_all(&buf[..n]).await {
                    c.err(&format!("tee: {name}: {e}\n")).await;
                    *ok = false;
                    status = 1;
                }
            }
        }
    }
    for (name, f, _) in files {
        if let Err(e) = f.close().await {
            c.err(&format!("tee: {name}: {e}\n")).await;
            status = 1;
        }
    }
    Ok(status)
}

pub(crate) async fn chmod(c: &Cmd<'_>) -> CmdResult {
    // There are no permissions or owners: validate the operands, change nothing.
    let files: Vec<&String> = c.args[1..]
        .iter()
        .filter(|a| !a.starts_with('-'))
        .skip(1)
        .collect();
    if files.is_empty() {
        return c.usage("missing operand").await;
    }
    let mut status = 0;
    for f in files {
        if let Err(e) = c.vfs().stat(&c.path(f)).await {
            c.err(&format!("{}: cannot access '{f}': {e}\n", c.name()))
                .await;
            status = 1;
        }
    }
    Ok(status)
}
