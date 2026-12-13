//! Fuzzing: random command lines must never panic or hang the parser, the
//! interpreter or any builtin, and must not leak file handles.
//!
//! `STATIONFS_FUZZ_ITERS` scales the number of iterations (default 1 = a
//! run of a few seconds), `STATIONFS_FUZZ_SEED` selects another sequence.

mod common;

use common::*;
use embassy_time::Duration;
use shell::parse::parse;
use shell::{ExecOutcome, ExecRequest};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

const SYNTAX: &[&str] = &[
    " ", " ", " ", ";", "\n", "|", "||", "&&", "&", "!", "(", ")", "{", "}", "((", "))", "[[",
    "]]", "[", "]", "<", ">", ">>", "<<", "<<-", "<<<", "2>", "2>&1", "&>", ">&", "<&", ">|", "<>",
    "'", "\"", "`", "\\", "$", "${", "$(", "$((", "#", "~", "*", "?", "=", "+=", ",", "..", ":-",
    ":=", ":+", ":?", "%", "%%", "##", "/", "//", "^", "^^", ",,", "@", "-", "--", "EOF", "'EOF'",
    ";;", ";&", "\t", "\r\n", "\\\n", "$'", "$\"",
];

const WORDS: &[&str] = &[
    "if",
    "then",
    "elif",
    "else",
    "fi",
    "for",
    "in",
    "do",
    "done",
    "while",
    "until",
    "case",
    "esac",
    "function",
    "select",
    "time",
    "echo",
    "printf",
    "cat",
    "ls",
    "cd",
    "pwd",
    "true",
    "false",
    ":",
    "test",
    "read",
    "set",
    "export",
    "unset",
    "local",
    "return",
    "exit",
    "break",
    "continue",
    "eval",
    "source",
    ".",
    "sh",
    "bash",
    "exec",
    "command",
    "type",
    "which",
    "xargs",
    "find",
    "grep",
    "sed",
    "cut",
    "sort",
    "uniq",
    "tr",
    "head",
    "tail",
    "wc",
    "tee",
    "cp",
    "mv",
    "rm",
    "mkdir",
    "rmdir",
    "touch",
    "stat",
    "du",
    "df",
    "hexdump",
    "xxd",
    "base64",
    "sha256sum",
    "md5sum",
    "seq",
    "sleep",
    "date",
    "env",
    "kill",
    "wait",
    "jobs",
    "ps",
    "help",
    "basename",
    "dirname",
    "realpath",
    "yes",
    "tac",
    "timeout",
    "trap",
    "shift",
    "screenshot",
    "tap",
    "swipe",
    "key",
    "play",
    "rec",
    "backlight",
    "tone",
    "say",
    "curl",
    "wget",
    "build",
    "run",
    "home",
    "wifi",
    "free",
    "python3",
    "sudo",
    "git",
];

const ARGS: &[&str] = &[
    "-n",
    "-e",
    "-l",
    "-a",
    "-r",
    "-rf",
    "-p",
    "-c",
    "-i",
    "-v",
    "-E",
    "-o",
    "-d",
    "-f",
    "-s",
    "-u",
    "-k",
    "-t",
    "-w",
    "-x",
    "-q",
    "-m",
    "-A",
    "-B",
    "-C",
    "-R",
    "-h",
    "-1",
    "-0",
    "-I",
    "{}",
    "--help",
    "--",
    "-name",
    "-type",
    "-exec",
    "-maxdepth",
    "-size",
    "-delete",
    "-print",
    "-o",
    "-a",
    "-eq",
    "-lt",
    "-f",
    "-d",
    "-z",
    "==",
    "!=",
    "=~",
    "0",
    "1",
    "2",
    "3",
    "10",
    "-1",
    "99999999999999999999",
    "0x10",
    "1.5",
    "a",
    "b",
    "x",
    "foo",
    "bar",
    "hello world",
    "/",
    ".",
    "..",
    "/tmp",
    "/home",
    "/dev/null",
    "/dev/zero",
    "/dev/screen.png",
    "/dev/touch",
    "/dev/speaker",
    "/dev/mic.wav",
    "/proc/meminfo",
    "/README.md",
    "/tmp/f",
    "/tmp/d",
    "f.txt",
    "*.txt",
    "/*",
    "/*/*",
    "[a-z]*",
    "{a,b,c}",
    "{1..5}",
    "{1..999999999}",
    "$x",
    "$HOME",
    "$?",
    "$#",
    "$@",
    "$*",
    "$1",
    "$RANDOM",
    "${x}",
    "${x:-d}",
    "${x#*/}",
    "${x%.*}",
    "${x/a/b}",
    "${#x}",
    "${x:1:2}",
    "${x^^}",
    "$(echo a)",
    "$(cat /README.md)",
    "$((1+2))",
    "$((1/0))",
    "$((x++))",
    "`echo b`",
    "x=1",
    "x=$y",
    "PATH=/",
    "IFS=",
    "s/a/b/",
    "s/a/b/g",
    "s|a|b|",
    "1,3p",
    "/a/d",
    "$p",
    "2q",
    "y/ab/ba/",
    "a\\(b\\)*",
    "(a|b)+",
    "[[:alpha:]]",
    "a{1,3}",
    "^$",
    ".*",
    "\\b",
    "[",
    "(",
    "%s",
    "%d",
    "%5.2f",
    "%x",
    "%%",
    "%c",
    "%b",
    "%*d",
    "%q",
    "\\n",
    "\\x41",
    "\\0",
    "a-z",
    "A-Z",
    "[:upper:]",
    "+%Y",
    "+%s",
    "@0",
    "0.01",
    "http://h/x",
    "é",
    "日本",
    "\u{1f600}",
    "\u{0}",
    "\u{7f}",
    "\u{feff}",
];

fn random_command(rng: &mut Rng) -> String {
    let mut s = String::new();
    let n = 1 + rng.below(18);
    for _ in 0..n {
        match rng.below(10) {
            0..=2 => s.push_str(rng.pick(SYNTAX)),
            3..=5 => {
                s.push_str(rng.pick(WORDS));
                s.push(' ');
            }
            6..=8 => {
                s.push_str(rng.pick(ARGS));
                s.push(' ');
            }
            _ => {
                // A few raw characters, including control and non-ASCII ones.
                for _ in 0..rng.below(4) {
                    let c = match rng.below(4) {
                        0 => (rng.below(0x20) as u8) as char,
                        1 => (0x20 + rng.below(0x5f) as u8) as char,
                        2 => char::from_u32(0x80 + rng.below(0x700) as u32).unwrap_or('?'),
                        _ => char::from_u32(0x4e00 + rng.below(0x100) as u32).unwrap_or('?'),
                    };
                    s.push(c);
                }
            }
        }
    }
    s
}

/// Structured scripts that are valid most of the time, to get deep into the interpreter.
fn structured_command(rng: &mut Rng) -> String {
    let simple = |rng: &mut Rng| -> String {
        let mut s = rng.pick(WORDS).to_string();
        for _ in 0..rng.below(4) {
            s.push(' ');
            let a = rng.pick(ARGS);
            if rng.below(3) == 0 {
                s.push('"');
                s.push_str(&a.replace('"', ""));
                s.push('"');
            } else {
                s.push_str(a);
            }
        }
        s
    };
    let mut s = simple(rng);
    for _ in 0..rng.below(4) {
        let next = simple(rng);
        s = match rng.below(12) {
            0 => format!("{s} | {next}"),
            1 => format!("{s} && {next}"),
            2 => format!("{s} || {next}"),
            3 => format!("{s}; {next}"),
            4 => format!("if {s}; then {next}; fi"),
            5 => format!("for i in 1 2 $x; do {s}; {next}; done"),
            6 => format!("( {s} ) > /tmp/f 2>&1; {next} < /tmp/f"),
            7 => format!("x=$({s}); {next}"),
            8 => format!("f() {{ {s}; }}; f a b | {next}"),
            9 => format!("{s} <<EOF\n$x {next}\nEOF"),
            10 => format!("case $x in a*) {s};; *) {next};; esac"),
            _ => format!("{{ {s} & }} ; {next}; wait"),
        };
    }
    s
}

fn seed(default: u64) -> u64 {
    std::env::var("STATIONFS_FUZZ_SEED")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(default, |v| {
            default ^ v.wrapping_mul(0x2545_F491_4F6C_DD1D) | 1
        })
}

fn iters() -> usize {
    std::env::var("STATIONFS_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

#[test]
fn parser_never_panics() {
    let mut rng = Rng(seed(0x9E37_79B9_7F4A_7C15));
    let mut ok = 0;
    let n = 60_000 * iters();
    for i in 0..n {
        let cmd = if i % 3 == 0 {
            structured_command(&mut rng)
        } else {
            random_command(&mut rng)
        };
        if parse(&cmd).is_ok() {
            ok += 1;
        }
    }
    // Truncations of valid scripts (every prefix) and raw byte soup.
    let corpus = include_str!("conformance/cases_shell.txt");
    let mut prefixes = 0;
    for (i, _) in corpus.char_indices().step_by(7) {
        let end = (i + 300).min(corpus.len());
        if corpus.is_char_boundary(end) {
            let _ = parse(&corpus[i..end]);
            prefixes += 1;
        }
    }
    for _ in 0..5000 * iters() {
        let bytes: Vec<u8> = (0..rng.below(60)).map(|_| rng.next() as u8).collect();
        let _ = parse(&String::from_utf8_lossy(&bytes));
    }
    println!("parser fuzz: {n} generated ({ok} valid), {prefixes} corpus slices");
    assert!(
        ok > n / 20,
        "generator produces too few valid scripts: {ok}"
    );
}

#[test]
fn interpreter_never_panics_or_hangs() {
    // Debug builds use several MB of stack at the nesting limit; release
    // builds must fit a small one (the same bound as in tests/limits.rs).
    let stack = if cfg!(debug_assertions) {
        64 << 20
    } else {
        128 << 10
    };
    std::thread::Builder::new()
        .stack_size(stack)
        .spawn(interpreter_fuzz)
        .unwrap()
        .join()
        .unwrap();
}

fn interpreter_fuzz() {
    let mut rng = Rng(seed(0xD1B5_4A32_D192_ED03));
    let n = 5000 * iters();
    let mut st = station();
    let (mut exited, mut aborted, mut by_code) = (0, 0, std::collections::BTreeMap::new());
    for i in 0..n {
        if i % 250 == 0 {
            // Fresh state now and then (the fuzzer removes and fills things).
            assert_eq!(
                st.root.open_handles(),
                0,
                "leaked handles before iteration {i}"
            );
            st = station();
            run(
                &st.s,
                "cd /tmp; mkdir -p d; echo 'a b c' > f; seq 1 50 > f.txt; x=abc/def.txt",
            );
        }
        let cmd = if i % 2 == 0 {
            structured_command(&mut rng)
        } else {
            random_command(&mut rng)
        };
        let started = std::time::Instant::now();
        let r = exec(
            &st.s,
            ExecRequest {
                command: &cmd,
                stdin: if i % 5 == 0 {
                    Some(b"line one\nline two\n\xff\x00bin\n")
                } else {
                    None
                },
                hard_timeout: Some(Duration::from_millis(25)),
                max_stdout: Some(64 * 1024),
                max_stderr: Some(64 * 1024),
                ..Default::default()
            },
        );
        assert!(
            started.elapsed().as_millis() < 5000,
            "command did not stop at its timeout: {cmd:?} ({:?})",
            started.elapsed()
        );
        match r.result.outcome {
            ExecOutcome::Exited(c) => {
                exited += 1;
                assert!((0..=255).contains(&c), "{cmd:?}: exit status {c}");
                *by_code.entry(c).or_insert(0usize) += 1;
            }
            _ => aborted += 1,
        }
        // Stop background jobs the command may have started.
        for j in st.s.jobs() {
            st.s.kill(j.id);
        }
    }
    run(&st.s, "true");
    assert_eq!(st.root.open_handles(), 0);
    assert_eq!(st.nodes.screen_holds(), 0);
    println!("interpreter fuzz: {n} commands, {exited} exited, {aborted} timed out; exit codes {by_code:?}");
    assert!(
        by_code.get(&0).copied().unwrap_or(0) > n / 20,
        "too few commands succeed"
    );
}
