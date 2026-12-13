//! `test` / `[` and the evaluator behind `[[ ... ]]`.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vfs::FileType;

use super::{Cmd, CmdResult};
use crate::glob;
use crate::interp::{Interp, LocalFut};
use crate::regex::{Flags, Regex};

struct Eval<'a> {
    sh: &'a Interp,
    args: &'a [String],
    /// `ops[i]` is false when argument `i` was quoted (so it is an operand
    /// even if it looks like an operator). Empty = everything may be an operator.
    ops: &'a [bool],
    pos: usize,
    /// `[[ ]]` semantics: `&&`/`||`, pattern matching for `==`, `=~`.
    cond: bool,
    depth: u32,
}

const UNARY: &[&str] = &[
    "-e", "-f", "-d", "-s", "-r", "-w", "-x", "-L", "-h", "-z", "-n", "-p", "-S", "-b", "-c", "-t",
    "-v", "-a", "-g", "-u", "-k", "-O", "-G", "-N",
];
const BINARY: &[&str] = &[
    "=", "==", "!=", "<", ">", "-eq", "-ne", "-lt", "-le", "-gt", "-ge", "-nt", "-ot", "-ef", "=~",
];

fn parse_int(s: &str) -> Result<i64, String> {
    s.trim()
        .parse::<i64>()
        .map_err(|_| format!("{s}: integer expression expected"))
}

impl<'a> Eval<'a> {
    fn peek(&self, off: usize) -> Option<&'a str> {
        self.args.get(self.pos + off).map(|s| s.as_str())
    }

    fn is_op(&self, off: usize, text: &str) -> bool {
        self.peek(off) == Some(text) && self.ops.get(self.pos + off).copied().unwrap_or(true)
    }

    fn op_in(&self, off: usize, set: &[&str]) -> bool {
        match self.peek(off) {
            Some(t) => set.contains(&t) && self.ops.get(self.pos + off).copied().unwrap_or(true),
            None => false,
        }
    }

    fn or<'s>(&'s mut self) -> LocalFut<'s, Result<bool, String>> {
        Box::pin(async move {
            self.depth += 1;
            if self.depth > 32 {
                return Err(String::from("expression nested too deeply"));
            }
            let mut v = self.and().await?;
            let op = if self.cond { "||" } else { "-o" };
            while self.is_op(0, op) {
                self.pos += 1;
                let r = self.and().await?;
                v = v || r;
            }
            self.depth -= 1;
            Ok(v)
        })
    }

    async fn and(&mut self) -> Result<bool, String> {
        let mut v = self.not().await?;
        let op = if self.cond { "&&" } else { "-a" };
        while self.is_op(0, op) && self.peek(1).is_some() {
            self.pos += 1;
            let r = self.not().await?;
            v = v && r;
        }
        Ok(v)
    }

    async fn not(&mut self) -> Result<bool, String> {
        let mut negate = false;
        // `!` is an operator unless it is the left operand of a binary operator.
        while self.is_op(0, "!")
            && self.peek(1).is_some()
            && !(self.op_in(1, BINARY) && self.peek(2).is_some())
        {
            negate = !negate;
            self.pos += 1;
        }
        let v = self.primary().await?;
        Ok(v != negate)
    }

    async fn stat(&self, p: &str) -> Option<vfs::Metadata> {
        if p.is_empty() {
            return None;
        }
        self.sh.vfs().stat(&self.sh.path(p)).await.ok()
    }

    async fn primary(&mut self) -> Result<bool, String> {
        let a = match self.peek(0) {
            Some(a) => a,
            None => return Err(String::from("argument expected")),
        };
        // operand OP operand
        if self.op_in(1, BINARY) && self.peek(2).is_some() {
            let op = self.peek(1).unwrap_or("");
            let b = self.peek(2).unwrap_or("");
            self.pos += 3;
            return self.binary(a, op, b).await;
        }
        if self.is_op(0, "(") {
            self.pos += 1;
            let v = self.or().await?;
            if !self.is_op(0, ")") {
                return Err(String::from("missing ')'"));
            }
            self.pos += 1;
            return Ok(v);
        }
        if self.op_in(0, UNARY) && self.peek(1).is_some() {
            let x = self.peek(1).unwrap_or("");
            self.pos += 2;
            return Ok(match a {
                "-z" => x.is_empty(),
                "-n" => !x.is_empty(),
                "-e" | "-a" => self.stat(x).await.is_some(),
                "-f" => self.stat(x).await.is_some_and(|m| m.kind == FileType::File),
                "-d" => self.stat(x).await.is_some_and(|m| m.kind == FileType::Dir),
                "-s" => self.stat(x).await.is_some_and(|m| m.size > 0),
                "-r" | "-x" | "-O" | "-G" => self.stat(x).await.is_some(),
                "-w" => self.stat(x).await.is_some_and(|m| !m.readonly),
                "-c" => self
                    .stat(x)
                    .await
                    .is_some_and(|m| m.kind == FileType::Device),
                "-v" => self.sh.var(x).is_some(),
                // No links, pipes, sockets, block devices, terminals or mode bits here.
                _ => false,
            });
        }
        self.pos += 1;
        Ok(!a.is_empty())
    }

    async fn binary(&mut self, a: &str, op: &str, b: &str) -> Result<bool, String> {
        Ok(match op {
            "=" | "==" => {
                if self.cond {
                    glob::glob_match(b, a)
                } else {
                    a == b
                }
            }
            "!=" => {
                if self.cond {
                    !glob::glob_match(b, a)
                } else {
                    a != b
                }
            }
            "<" => a < b,
            ">" => a > b,
            "=~" => {
                let re = Regex::new(
                    b,
                    Flags {
                        extended: true,
                        icase: false,
                    },
                )
                .map_err(|e| crate::regex::describe(&e))?;
                re.is_match(a.as_bytes())
            }
            "-nt" | "-ot" => {
                let ma = self.stat(a).await;
                let mb = self.stat(b).await;
                match (ma, mb, op) {
                    (Some(x), Some(y), "-nt") => x.mtime > y.mtime,
                    (Some(x), Some(y), _) => x.mtime < y.mtime,
                    (Some(_), None, "-nt") => true,
                    (None, Some(_), "-ot") => true,
                    _ => false,
                }
            }
            "-ef" => {
                !a.is_empty() && self.sh.path(a) == self.sh.path(b) && self.stat(a).await.is_some()
            }
            _ => {
                let (x, y) = if self.cond {
                    // [[ ]] evaluates both sides arithmetically.
                    (self.sh.arith(a)?, self.sh.arith(b)?)
                } else {
                    (parse_int(a)?, parse_int(b)?)
                };
                match op {
                    "-eq" => x == y,
                    "-ne" => x != y,
                    "-lt" => x < y,
                    "-le" => x <= y,
                    "-gt" => x > y,
                    _ => x >= y,
                }
            }
        })
    }
}

async fn run(sh: &Interp, args: &[String], ops: &[bool], cond: bool) -> Result<bool, String> {
    if args.is_empty() {
        return Ok(false);
    }
    let mut e = Eval {
        sh,
        args,
        ops,
        pos: 0,
        cond,
        depth: 0,
    };
    let v = e.or().await?;
    if e.pos < args.len() {
        return Err(if cond {
            format!("syntax error near '{}'", args[e.pos])
        } else {
            String::from("too many arguments")
        });
    }
    Ok(v)
}

/// Evaluate the words of `[[ ... ]]`. In the pattern operand of `==`/`!=`
/// the caller already produced a glob pattern.
pub(crate) async fn eval_cond(sh: &Interp, args: &[String], ops: &[bool]) -> Result<bool, String> {
    run(sh, args, ops, true).await
}

pub(crate) async fn test_cmd(c: &Cmd<'_>) -> CmdResult {
    let mut args: Vec<String> = c.args[1..].to_vec();
    if c.name() == "[" {
        if args.last().map(|s| s.as_str()) != Some("]") {
            c.err("[: missing `]'\n").await;
            return Ok(2);
        }
        args.pop();
    }
    match run(c.sh, &args, &[], false).await {
        Ok(v) => Ok(!v as i32),
        Err(msg) => {
            c.err(&format!("{}: {}\n", c.name(), msg)).await;
            Ok(2)
        }
    }
}
