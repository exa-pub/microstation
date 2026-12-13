//! Builtin commands and their dispatch.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use vfs::{self, OpenFlags, Vfs};

use super::interp::{Ctl, Interp, Res};
use super::io::{Io, IoError, IoResult, LineReader, Stream};

mod core_cmds;
mod device;
mod files;
mod sys;
pub(crate) mod test;
mod text;

/// Why a builtin stopped early.
pub(crate) enum Stop {
    Io(IoError),
    Ctl(Ctl),
}

impl From<IoError> for Stop {
    fn from(e: IoError) -> Stop {
        Stop::Io(e)
    }
}

impl From<vfs::Error> for Stop {
    fn from(e: vfs::Error) -> Stop {
        Stop::Io(IoError::Fs(e))
    }
}

impl From<Ctl> for Stop {
    fn from(c: Ctl) -> Stop {
        Stop::Ctl(c)
    }
}

pub(crate) type CmdResult = Result<i32, Stop>;

/// Invocation context of a builtin.
pub(crate) struct Cmd<'a> {
    pub sh: &'a Interp,
    /// `args[0]` is the command name.
    pub args: &'a [String],
    pub io: &'a Io,
}

impl<'a> Cmd<'a> {
    pub fn name(&self) -> &str {
        &self.args[0]
    }

    pub fn vfs(&self) -> &Vfs {
        self.sh.vfs()
    }

    pub fn path(&self, p: &str) -> String {
        self.sh.path(p)
    }

    pub async fn out(&self, s: &str) -> IoResult<()> {
        self.io.stdout.write_all(s.as_bytes()).await
    }

    pub async fn out_bytes(&self, b: &[u8]) -> IoResult<()> {
        self.io.stdout.write_all(b).await
    }

    /// Write to stderr, ignoring errors.
    pub async fn err(&self, s: &str) {
        let _ = self.io.stderr.write_all(s.as_bytes()).await;
    }

    /// Print `name: msg` on stderr and return status 1.
    pub async fn fail(&self, msg: &str) -> CmdResult {
        self.err(&format!("{}: {}\n", self.name(), msg)).await;
        Ok(1)
    }

    /// Print `name: msg` on stderr and return status 2 (usage errors).
    pub async fn usage(&self, msg: &str) -> CmdResult {
        self.err(&format!(
            "{}: {}\nTry '{} --help' for more information.\n",
            self.name(),
            msg,
            self.name()
        ))
        .await;
        Ok(2)
    }

    pub fn limits(&self) -> &super::interp::Limits {
        &self.sh.core.limits
    }

    /// Open an input: a file path, or stdin for `-`.
    pub async fn open_input(&self, arg: &str) -> Result<Stream, vfs::Error> {
        if arg == "-" {
            return Ok(self.io.stdin.clone());
        }
        let p = self.path(arg);
        let f = self.vfs().open(&p, OpenFlags::READ).await?;
        Ok(Stream::File(alloc::rc::Rc::new(f)))
    }

    pub fn lines(&self, src: Stream) -> LineReader {
        LineReader::new(src, self.limits().max_line)
    }
}

/// Parsed command-line options.
pub(crate) struct Opts {
    short: Vec<(char, Option<String>)>,
    long: Vec<(String, Option<String>)>,
    pub args: Vec<String>,
}

impl Opts {
    pub fn has(&self, c: char) -> bool {
        self.short.iter().any(|(k, _)| *k == c)
    }

    /// Value of the last occurrence of a short option.
    pub fn val(&self, c: char) -> Option<&str> {
        self.short
            .iter()
            .rev()
            .find(|(k, _)| *k == c)
            .and_then(|(_, v)| v.as_deref())
    }

    /// All values of a repeatable short option.
    pub fn vals(&self, c: char) -> Vec<&str> {
        self.short
            .iter()
            .filter(|(k, _)| *k == c)
            .filter_map(|(_, v)| v.as_deref())
            .collect()
    }

    pub fn has_long(&self, name: &str) -> bool {
        self.long.iter().any(|(k, _)| k == name)
    }

    pub fn long_val(&self, name: &str) -> Option<&str> {
        self.long
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .and_then(|(_, v)| v.as_deref())
    }

    pub fn long_vals(&self, name: &str) -> Vec<&str> {
        self.long
            .iter()
            .filter(|(k, _)| k == name)
            .filter_map(|(_, v)| v.as_deref())
            .collect()
    }
}

/// Parse options. `spec` lists the accepted short options, a `:` after a
/// letter means it takes a value (`"n:c:q"`). `long` lists accepted long
/// options, a trailing `=` means it takes a value (`"include="`).
/// Options may follow operands (GNU style); `--` ends them.
pub(crate) fn getopt(args: &[String], spec: &str, long: &[&str]) -> Result<Opts, String> {
    let mut o = Opts {
        short: Vec::new(),
        long: Vec::new(),
        args: Vec::new(),
    };
    let takes_value = |c: char| -> Option<bool> {
        let i = spec.find(c)?;
        Some(spec[i + c.len_utf8()..].starts_with(':'))
    };
    let mut i = 1;
    while i < args.len() {
        let a = &args[i];
        i += 1;
        if a == "--" {
            o.args.extend(args[i..].iter().cloned());
            break;
        }
        if let Some(rest) = a.strip_prefix("--") {
            let (name, inline) = match rest.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (rest, None),
            };
            if name == "help" {
                o.long.push(("help".to_string(), None));
                continue;
            }
            let want_value = if long.contains(&format!("{name}=").as_str()) {
                true
            } else if long.contains(&name) {
                false
            } else {
                return Err(format!("unrecognized option '--{name}'"));
            };
            let value = if want_value {
                match inline {
                    Some(v) => Some(v),
                    None => {
                        if i < args.len() {
                            i += 1;
                            Some(args[i - 1].clone())
                        } else {
                            return Err(format!("option '--{name}' requires an argument"));
                        }
                    }
                }
            } else {
                None
            };
            o.long.push((name.to_string(), value));
            continue;
        }
        if a.len() > 1 && a.starts_with('-') {
            for (ci, c) in a[1..].char_indices() {
                match takes_value(c) {
                    None => return Err(format!("invalid option -- '{c}'")),
                    Some(false) => o.short.push((c, None)),
                    Some(true) => {
                        let rest = &a[1 + ci + c.len_utf8()..];
                        let v = if !rest.is_empty() {
                            rest.to_string()
                        } else if i < args.len() {
                            i += 1;
                            args[i - 1].clone()
                        } else {
                            return Err(format!("option requires an argument -- '{c}'"));
                        };
                        o.short.push((c, Some(v)));
                        break;
                    }
                }
            }
            continue;
        }
        o.args.push(a.clone());
    }
    Ok(o)
}

/// Parse options or print the usage error and return status 2.
macro_rules! opts {
    ($c:expr, $spec:expr) => {
        opts!($c, $spec, &[])
    };
    ($c:expr, $spec:expr, $long:expr) => {
        match $crate::builtins::getopt($c.args, $spec, $long) {
            Ok(o) => o,
            Err(msg) => return $c.usage(&msg).await,
        }
    };
}
pub(crate) use opts;

/// Days-to-civil conversion: `(year, month, day, hour, minute, second)` in UTC.
pub(crate) fn civil_from_unix(unix: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (unix / 86400) as i64;
    let secs = (unix % 86400) as u32;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d, secs / 3600, (secs / 60) % 60, secs % 60)
}

/// Category, name and one-line description of every command, for `help`.
/// The description doubles as the `--help` text.
pub(crate) const HELP: &[(&str, &str, &str)] = &[
    ("files", "ls", "ls [-l -a -1 -R -h -d -t -S -r] [path...]   list directory contents"),
    ("files", "cat", "cat [-n] [file...]   print files (or stdin)"),
    ("files", "head", "head [-n N | -c N] [file...]   first lines/bytes"),
    ("files", "tail", "tail [-n N | -n +N | -c N] [file...]   last lines/bytes"),
    ("files", "wc", "wc [-l -w -c -m] [file...]   count lines, words, bytes"),
    ("files", "cp", "cp [-r] src... dst   copy files or directories"),
    ("files", "mv", "mv src... dst   move or rename"),
    ("files", "rm", "rm [-r -f] path...   remove files or directories"),
    ("files", "mkdir", "mkdir [-p] dir...   create directories"),
    ("files", "rmdir", "rmdir dir...   remove empty directories"),
    ("files", "touch", "touch file...   create a file or update its time"),
    ("files", "stat", "stat [-c FORMAT] path...   file status (%n %s %F %Y %y %a %A)"),
    ("files", "find", "find [path...] [-name P] [-iname P] [-path P] [-type f|d] [-maxdepth N] [-mindepth N] [-size [+-]N[ckM]] [-newer F] [-empty] [-delete] [-print] [-exec cmd {} ;]"),
    ("files", "du", "du [-s -h -a] [-d N] [path...]   disk usage"),
    ("files", "df", "df [-h] [path]   filesystem space"),
    #[cfg(feature = "extra")]
    ("files", "tee", "tee [-a] file...   copy stdin to files and stdout"),
    ("files", "realpath", "realpath path...   print the absolute path"),
    ("files", "basename", "basename path [suffix]"),
    ("files", "dirname", "dirname path"),
    ("text", "grep", "grep [-i -n -v -c -l -L -r -E -F -w -x -q -o -H -h -s] [-m N] [-A N] [-B N] [-C N] [--include=GLOB] [-e PAT] pattern [file...]"),
    ("text", "sed", "sed [-n] [-E] [-i] [-e SCRIPT] 's/re/repl/[gipN]' | [addr[,addr]]p|d|q [file...]   (only s, p, d, q)"),
    ("text", "cut", "cut -d DELIM -f LIST | -c LIST [file...]"),
    ("text", "sort", "sort [-r -n -u -f] [-t SEP] [-k N] [file...]   (input must fit the sort limit)"),
    ("text", "uniq", "uniq [-c -d -u] [file]"),
    ("text", "tr", "tr [-d -s -c] set1 [set2]"),
    #[cfg(feature = "extra")]
    ("text", "xargs", "xargs [-n N] [-I {}] [cmd [args...]]   build commands from stdin"),
    ("text", "hexdump", "hexdump [-C] [-n N] [-s OFF] [file]"),
    #[cfg(feature = "extra")]
    ("text", "xxd", "xxd [-l N] [-s OFF] [-p] [-r -p] [file]"),
    ("text", "base64", "base64 [-d] [-w N] [file]"),
    ("text", "sha256sum", "sha256sum [file...]"),
    #[cfg(feature = "extra")]
    ("text", "md5sum", "md5sum [file...]"),
    ("text", "seq", "seq [first [step]] last"),
    ("shell", "echo", "echo [-n] [-e] args..."),
    ("shell", "printf", "printf FORMAT [args...]   (%s %d %i %u %x %X %o %c %b %f %e %g %%)"),
    ("shell", "test", "test EXPR  /  [ EXPR ]  /  [[ EXPR ]]"),
    ("shell", "cd", "cd [dir | -]"),
    ("shell", "pwd", "pwd"),
    ("shell", "export", "export [NAME[=VALUE]...]"),
    ("shell", "unset", "unset NAME..."),
    ("shell", "env", "env [NAME=VALUE...] [cmd]   print or set the environment"),
    ("shell", "set", "set [-e -u -x] [-o pipefail] [--] [args...]"),
    ("shell", "read", "read [-r] [-p PROMPT] NAME...   read a line from stdin"),
    ("shell", "source", "source FILE  /  . FILE   run a script in this shell"),
    ("shell", "sh", "sh [-c CMD | FILE [args...]]   (bash is the same interpreter)"),
    ("shell", "eval", "eval ARGS..."),
    ("shell", "exit", "exit [N]"),
    ("shell", "sleep", "sleep SECONDS   (fractions allowed)"),
    ("shell", "timeout", "timeout SECONDS cmd [args...]"),
    ("shell", "time", "time cmd [args...]"),
    ("shell", "which", "which NAME...  /  type NAME  /  command -v NAME"),
    ("shell", "jobs", "jobs   list background jobs (start one with `cmd &`)"),
    ("shell", "wait", "wait [PID...]"),
    ("shell", "kill", "kill PID|%N...   stop a background job"),
    ("shell", "ps", "ps   list the shell's jobs"),
    ("shell", "true", "true / false / :"),
    ("shell", "help", "help [command]"),
    ("system", "date", "date [-u] [+FORMAT]   (%Y %m %d %H %M %S %s %F %T %a %b %j %Z %z %e %y %R %D %N)"),
    ("system", "uname", "uname [-a -s -n -r -m]"),
    ("system", "hostname", "hostname"),
    ("system", "whoami", "whoami / id"),
    ("system", "free", "free   memory (same data as /proc/meminfo)"),
    ("system", "uptime", "uptime"),
    ("system", "reboot", "reboot   restart the device"),
    ("device", "screenshot", "screenshot [file.png|file.bmp]   save the screen (default /tmp/screenshot.png)"),
    ("device", "tap", "tap X Y [MS]   touch the screen (320x240)"),
    ("device", "swipe", "swipe X1 Y1 X2 Y2 [MS]"),
    ("device", "key", "key A|B|C [MS]   press a button below the screen"),
    ("device", "play", "play FILE.wav | -   play WAV/PCM audio"),
    ("device", "rec", "rec FILE.wav SECONDS   record from the microphone"),
    ("device", "tone", "tone HZ MS   beep"),
    ("device", "say", "say TEXT...   speak text"),
    ("device", "backlight", "backlight [0-100]   show or set the screen brightness"),
    ("device", "vibrate", "vibrate MS"),
    ("device", "notify", "notify TEXT...   show a notification on the screen"),
    ("device", "battery", "battery   battery state (same as /proc/battery)"),
    ("device", "wifi", "wifi status | scan"),
    ("network", "curl", "curl [-s -S -L -f -i -I -k] [-X M] [-H 'K: V'] [-d DATA|@file] [--data-binary @file] [-o FILE] [-O] [-u U:P] [-A UA] [-m SECS] [-w '%{http_code}'] URL   (http is an alias)"),
    #[cfg(feature = "extra")]
    ("network", "wget", "wget [-q] [-O FILE] URL"),
    ("apps", "build", "build SRC.rs|SRC.c [-o OUT.wasm]   compile an app on a build server (developer stations)"),
    ("apps", "run", "run APP.wasm [args...]   run an app until it exits (add & for background)"),
    ("apps", "apps", "apps   list installed and running apps"),
    ("apps", "stop", "stop APP   stop a running app"),
    ("apps", "home", "home set APP.wasm | home set clock | home show   choose the home screen"),
];

fn help_text(name: &str) -> Option<&'static str> {
    HELP.iter().find(|(_, n, _)| *n == name).map(|(_, _, t)| *t)
}

/// Aliases that share the help entry of another command.
fn help_alias(name: &str) -> &str {
    match name {
        "[" | "[[" => "test",
        "." => "source",
        "bash" => "sh",
        "type" | "command" => "which",
        "false" | ":" => "true",
        "id" => "whoami",
        "http" => "curl",
        "egrep" | "fgrep" => "grep",
        "printenv" => "env",
        n => n,
    }
}

/// One hint line for a command that does not exist here.
fn not_found_hint(name: &str) -> &'static str {
    match name {
        "python" | "python3" | "pip" | "pip3" | "node" | "npm" | "npx" | "deno" | "bun" | "ruby" | "perl"
        | "php" | "lua" | "java" | "go" | "tclsh" => {
            "no interpreters here: write a Rust or C app (see /API.md), then `build` and `run` it; for small jobs use the shell builtins (`help`)"
        }
        "gcc" | "cc" | "g++" | "clang" | "rustc" | "cargo" | "make" | "cmake" | "ld" => {
            "no local compiler: `build SRC.rs|SRC.c` compiles to wasm on the build server, then `run APP.wasm` (see /API.md)"
        }
        "apt" | "apt-get" | "dpkg" | "yum" | "dnf" | "apk" | "brew" | "pacman" | "snap" | "opkg" => {
            "no package manager: the command set is fixed (see `help`); new programs are wasm apps (see /API.md)"
        }
        "sudo" | "su" | "doas" => "you already have full access: run the command without it",
        "git" | "svn" | "hg" => "no version control here: upload files or fetch them with `curl -o`",
        "vi" | "vim" | "nano" | "emacs" | "less" | "more" | "man" | "top" | "htop" | "watch" | "tmux"
        | "screen" => {
            "no interactive programs: use cat/head/tail/sed, `cat > file <<'EOF'`, or upload files; `help` lists commands"
        }
        "awk" | "gawk" | "jq" | "bc" | "expr" => {
            "not available: use cut/sed/grep/tr/sort and $((...)) arithmetic (see `help`)"
        }
        "diff" | "patch" | "cmp" => "not available: compare with sha256sum, or view files with cat/grep -n",
        "tar" | "zip" | "unzip" | "gzip" | "gunzip" | "bzip2" | "xz" | "zcat" => {
            "no archive tools: transfer files one by one (upload, `curl -o`)"
        }
        "ssh" | "scp" | "sftp" | "rsync" | "nc" | "ncat" | "telnet" | "ftp" | "ping" | "ip" | "ifconfig"
        | "netstat" | "ss" | "nslookup" | "dig" | "iwconfig" => {
            "networking is limited to `curl`/`wget` (HTTP/HTTPS) and `wifi status|scan`"
        }
        "systemctl" | "service" | "journalctl" | "dmesg" | "mount" | "umount" | "lsblk" | "fdisk" | "docker"
        | "crontab" | "nproc" | "lscpu" | "lsusb" => {
            "this is a microcontroller without an OS: see /README.md, /proc/* and `help`"
        }
        "ln" => "links are not supported by the filesystem: use cp",
        // the `extra` tier, when this build leaves it out (the arms are never reached otherwise)
        "xxd" => "not in this firmware: `hexdump -C FILE` shows bytes, `base64 FILE` makes them text",
        "md5sum" => "not in this firmware: use sha256sum",
        "tac" => "not in this firmware: number the lines (`grep -n ''`) or take the end with `tail -n N`",
        "tee" => "not in this firmware: write the file with `>` or `>>`, then `cat` it",
        "xargs" => "not in this firmware: use a loop, `for f in $(CMD); do ...; done`, or `find ... -exec CMD {} \\;`",
        "wget" => "not in this firmware: `curl -s -o FILE URL` downloads a file",
        "history" | "fg" | "bg" | "disown" | "getopts" | "ulimit" | "umask" | "pushd" | "popd" | "let"
        | "shopt" | "bind" | "complete" | "mapfile" | "readarray" | "select" => {
            "this shell builtin is not implemented (see `help` for what is)"
        }
        _ => "this is a MicroStation (a microcontroller, no OS): run `help` or read /README.md",
    }
}

/// Run a builtin or other command by name.
pub(crate) fn dispatch<'a>(
    sh: &'a Interp,
    argv: &'a [String],
    io: &'a Io,
) -> super::interp::LocalFut<'a, Res> {
    alloc::boxed::Box::pin(dispatch_inner(sh, argv, io))
}

/// The future of one builtin, boxed: the dispatcher awaits about a hundred different futures;
/// inlined into it they made one state machine of 190 KB (Xtensa) whose frame was as large as
/// the largest builtin's.
type BuiltinFut<'a> =
    core::pin::Pin<alloc::boxed::Box<dyn core::future::Future<Output = CmdResult> + 'a>>;

/// Entry point of a builtin.
type Builtin = for<'a> fn(&'a Cmd<'a>) -> BuiltinFut<'a>;

/// The command table: every name with its entry point, in two tiers.
///
/// * The `core` tier (no attribute) is always built: what the skill text
///   (`crates/station/assets/skill.md`), `/README.md` and ARCHITECTURE §6 promise the bot, the
///   builtins of the shell language, and everything that costs next to nothing.
/// * The `extra` tier (`#[cfg(feature = "extra")]`) needs that cargo feature. It is on by
///   default, so the host tests and the conformance suite cover it; the firmware builds
///   without it. Each extra command has a substitute in `core`, named by the hint a missing
///   command prints ([`not_found_hint`]).
///
/// Moving a command between the tiers: its attribute here and on its `HELP` line, and the hint.
/// Flash budget and rules: `docs/decisions/image-size.md`.
macro_rules! builtins {
    ($( $(#[$tier:meta])* $name:literal => $f:path; )*) => {
        const BUILTINS: &[(&str, Builtin)] = &[
            $(
                $(#[$tier])*
                ($name, (|c| alloc::boxed::Box::pin($f(c))) as Builtin),
            )*
        ];
    };
}

builtins! {
    // shell
    "cd" => core_cmds::cd;
    "pwd" => core_cmds::pwd;
    "echo" => core_cmds::echo;
    "printf" => core_cmds::printf;
    "export" => core_cmds::export;
    "unset" => core_cmds::unset;
    "set" => core_cmds::set;
    "shift" => core_cmds::shift;
    "exit" => core_cmds::exit;
    "return" => core_cmds::ret;
    "break" => core_cmds::break_continue;
    "continue" => core_cmds::break_continue;
    "eval" => core_cmds::eval;
    "source" => core_cmds::source;
    "." => core_cmds::source;
    "sh" => core_cmds::sh;
    "bash" => core_cmds::sh;
    "dash" => core_cmds::sh;
    "ash" => core_cmds::sh;
    "zsh" => core_cmds::sh;
    "read" => core_cmds::read;
    "wait" => core_cmds::wait;
    "jobs" => core_cmds::jobs;
    "ps" => core_cmds::jobs;
    "kill" => core_cmds::kill;
    "pkill" => core_cmds::kill;
    "killall" => core_cmds::kill;
    "local" => core_cmds::local;
    "declare" => core_cmds::local;
    "typeset" => core_cmds::local;
    "readonly" => core_cmds::local;
    "trap" => core_cmds::trap;
    "command" => core_cmds::command;
    "builtin" => core_cmds::command;
    "type" => core_cmds::type_cmd;
    "which" => core_cmds::type_cmd;
    "exec" => core_cmds::exec;
    "time" => core_cmds::time;
    "timeout" => core_cmds::timeout;
    "nohup" => core_cmds::passthrough;
    "nice" => core_cmds::passthrough;
    "stdbuf" => core_cmds::passthrough;
    "setsid" => core_cmds::passthrough;
    #[cfg(feature = "extra")]
    "xargs" => core_cmds::xargs;
    "test" => test::test_cmd;
    "[" => test::test_cmd;
    "sleep" => core_cmds::sleep;
    "usleep" => core_cmds::sleep;
    "env" => core_cmds::env;
    "printenv" => core_cmds::env;
    "help" => core_cmds::help;
    "seq" => core_cmds::seq;
    "basename" => core_cmds::basename;
    "dirname" => core_cmds::dirname;
    "realpath" => core_cmds::realpath;
    "readlink" => core_cmds::realpath;
    "yes" => core_cmds::yes;
    // files
    "ls" => files::ls;
    "ll" => files::ls;
    "dir" => files::ls;
    "cat" => files::cat;
    "head" => files::head;
    "tail" => files::tail;
    "wc" => files::wc;
    "cp" => files::cp;
    "mv" => files::mv;
    "rm" => files::rm;
    "unlink" => files::rm;
    "mkdir" => files::mkdir;
    "rmdir" => files::rmdir;
    "touch" => files::touch;
    "stat" => files::stat;
    "find" => files::find;
    "du" => files::du;
    "df" => files::df;
    #[cfg(feature = "extra")]
    "tee" => files::tee;
    "chmod" => files::chmod;
    "chown" => files::chmod;
    "chgrp" => files::chmod;
    // text
    "grep" => text::grep;
    "egrep" => text::grep;
    "fgrep" => text::grep;
    "rg" => text::grep;
    "sed" => text::sed;
    "cut" => text::cut;
    "sort" => text::sort;
    "uniq" => text::uniq;
    "tr" => text::tr;
    "hexdump" => text::hexdump;
    "hd" => text::hexdump;
    #[cfg(feature = "extra")]
    "xxd" => text::xxd;
    "base64" => text::base64;
    "sha256sum" => text::sums;
    #[cfg(feature = "extra")]
    "md5sum" => text::sums;
    #[cfg(feature = "extra")]
    "tac" => text::tac;
    // system
    "date" => sys::date;
    "uname" => sys::uname;
    "hostname" => sys::hostname;
    "whoami" => sys::whoami;
    "id" => sys::id;
    "uptime" => sys::uptime;
    "reboot" => sys::reboot;
    "shutdown" => sys::reboot;
    "poweroff" => sys::reboot;
    "halt" => sys::reboot;
    // device, network, apps
    "screenshot" => device::screenshot;
    "tap" => device::tap;
    "swipe" => device::swipe;
    "key" => device::key;
    "play" => device::play;
    "aplay" => device::play;
    "rec" => device::rec;
    "arecord" => device::rec;
    "backlight" => device::backlight;
    "tone" => device::tone;
    "beep" => device::tone;
    "say" => device::say;
    "espeak" => device::say;
    "vibrate" => device::vibrate;
    "notify" => device::notify;
    "notify-send" => device::notify;
    "wifi" => device::wifi;
    "curl" => device::curl;
    "http" => device::curl;
    #[cfg(feature = "extra")]
    "wget" => device::wget;
    "build" => device::build;
    "run" => device::run;
    "stop" => device::stop;
    "home" => device::home;
}

fn builtin(name: &str) -> Option<Builtin> {
    BUILTINS.iter().find(|(n, _)| *n == name).map(|(_, f)| *f)
}

async fn dispatch_inner(sh: &Interp, argv: &[String], io: &Io) -> Res {
    if argv.is_empty() {
        return Ok(0);
    }
    let c = Cmd { sh, args: argv, io };
    let name = argv[0].as_str();
    // `--help` works for every command with a help entry.
    if argv.len() == 2 && argv[1] == "--help" {
        if let Some(t) = help_text(help_alias(name)) {
            let _ = c.out(&format!("usage: {t}\n")).await;
            return Ok(0);
        }
    }
    let r: CmdResult = match name {
        ":" | "true" | "clear" | "reset" | "sync" => Ok(0),
        "false" => Ok(1),
        "alias" | "unalias" => {
            c.fail("aliases are not supported; define a function instead")
                .await
        }
        "free" => sys::proc_cat(&c, "/proc/meminfo").await,
        "battery" => sys::proc_cat(&c, "/proc/battery").await,
        "apps" => sys::proc_cat(&c, "/proc/apps").await,
        _ => match builtin(name) {
            Some(f) => f(&c).await,
            None => other(&c).await,
        },
    };
    match r {
        // Exit statuses are 0..=255, whatever an embedder's command returns.
        Ok(s) => Ok(s & 0xff),
        Err(Stop::Ctl(ctl)) => Err(ctl),
        Err(Stop::Io(IoError::BrokenPipe)) => Ok(141),
        Err(Stop::Io(IoError::Fs(e))) => {
            c.err(&format!("{name}: write error: {e}\n")).await;
            Ok(1)
        }
    }
}

/// True for names handled by [`dispatch`] itself (for `type` / `which`).
pub(crate) fn is_builtin(name: &str) -> bool {
    if name == "tac" && !cfg!(feature = "extra") {
        return false;
    }
    help_text(help_alias(name)).is_some()
        || matches!(
            name,
            "shift"
                | "return"
                | "break"
                | "continue"
                | "local"
                | "declare"
                | "typeset"
                | "readonly"
                | "trap"
                | "exec"
                | "nohup"
                | "yes"
                | "clear"
                | "chmod"
                | "chown"
                | "tac"
                | "printenv"
                | "id"
                | "dash"
                | "egrep"
                | "fgrep"
                | "builtin"
                | "usleep"
        )
}

/// Not a builtin: a registered external command, a script or app path, or
/// "command not found" with a hint.
async fn other(c: &Cmd<'_>) -> CmdResult {
    let name = c.name();
    let ext =
        c.sh.core
            .externals
            .borrow()
            .iter()
            .find(|e| e.name() == name)
            .cloned();
    if let Some(ext) = ext {
        let cwd = c.sh.cwd();
        let env = c.sh.st.borrow().exported();
        let mut stdin = c.io.stdin.clone();
        let mut stdout = c.io.stdout.clone();
        let mut stderr = c.io.stderr.clone();
        let status = ext
            .run(super::env::ExtArgs {
                argv: c.args,
                cwd: &cwd,
                env: &env,
                vfs: c.vfs(),
                stdin: &mut stdin,
                stdout: &mut stdout,
                stderr: &mut stderr,
            })
            .await;
        return Ok(status);
    }
    if name.contains('/') {
        return core_cmds::run_path(c).await;
    }
    c.err(&format!(
        "sh: {name}: command not found\nhint: {}\n",
        not_found_hint(name)
    ))
    .await;
    Ok(127)
}

/// Copy a stream to another in small chunks. Returns the number of bytes.
pub(crate) async fn copy_stream(src: &Stream, dst: &Stream) -> Result<u64, Stop> {
    let mut buf = alloc::vec![0u8; 512];
    let mut total = 0u64;
    loop {
        let n = src.read(&mut buf).await?;
        if n == 0 {
            return Ok(total);
        }
        dst.write_all(&buf[..n]).await?;
        total += n as u64;
    }
}

/// Parse a non-negative decimal number with an optional size suffix
/// (`k`, `K`, `M`, `G`, `b` = 512).
pub(crate) fn parse_size(s: &str) -> Option<u64> {
    let (num, mul) = match s.chars().last()? {
        'k' | 'K' => (&s[..s.len() - 1], 1024),
        'M' | 'm' => (&s[..s.len() - 1], 1024 * 1024),
        'G' | 'g' => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        'b' => (&s[..s.len() - 1], 512),
        'c' => (&s[..s.len() - 1], 1),
        _ => (s, 1),
    };
    num.parse::<u64>().ok().and_then(|n| n.checked_mul(mul))
}

/// Format a size like `ls -h` / `du -h` (powers of 1024, one decimal below 10).
pub(crate) fn human_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["", "K", "M", "G", "T"];
    if n < 1024 {
        return n.to_string();
    }
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    // GNU rounds up.
    if v < 10.0 {
        let t = libm_ceil(v * 10.0) / 10.0;
        if t < 10.0 {
            return format!("{t:.1}{}", UNITS[u]);
        }
        return format!("{}{}", t as u64, UNITS[u]);
    }
    format!("{}{}", libm_ceil(v) as u64, UNITS[u])
}

fn libm_ceil(v: f64) -> f64 {
    let t = v as u64 as f64;
    if t < v {
        t + 1.0
    } else {
        t
    }
}
