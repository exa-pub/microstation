//! Integer arithmetic for `$(( ))` and `(( ))`: C-like operators over `i64`
//! with variables, assignment and short-circuit evaluation.

use alloc::format;
use alloc::string::{String, ToString};

/// Variable access for the evaluator.
pub trait ArithEnv {
    fn get(&self, name: &str) -> Option<String>;
    fn set(&mut self, name: &str, value: i64);
}

struct Parser<'a> {
    s: &'a [u8],
    pos: usize,
    env: &'a mut dyn ArithEnv,
    /// When > 0 we are inside an unevaluated branch: no side effects, no errors.
    skip: u32,
    depth: u32,
}

type Res = Result<i64, String>;

/// Maximum nesting of parentheses / unary operators / right-hand sides.
const MAX_DEPTH: u32 = 24;

/// Evaluate an arithmetic expression. An empty expression is 0.
pub fn eval(expr: &str, env: &mut dyn ArithEnv) -> Res {
    eval_depth(expr, env, 0)
}

fn eval_depth(expr: &str, env: &mut dyn ArithEnv, depth: u32) -> Res {
    let mut p = Parser {
        s: expr.as_bytes(),
        pos: 0,
        env,
        skip: 0,
        depth,
    };
    p.ws();
    if p.pos >= p.s.len() {
        return Ok(0);
    }
    let v = p.comma()?;
    p.ws();
    if p.pos < p.s.len() {
        return Err(format!(
            "arithmetic syntax error near \"{}\"",
            String::from_utf8_lossy(&p.s[p.pos..])
        ));
    }
    Ok(v)
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.pos < self.s.len() && self.s[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self, t: &str) -> bool {
        self.s[self.pos..].starts_with(t.as_bytes())
    }

    fn eat(&mut self, t: &str) -> bool {
        self.ws();
        if self.peek(t) {
            self.pos += t.len();
            true
        } else {
            false
        }
    }

    /// Eat operator `t` unless it is a prefix of a longer operator in `not`.
    fn eat_op(&mut self, t: &str, not: &[&str]) -> bool {
        self.ws();
        if !self.peek(t) || not.iter().any(|n| self.peek(n)) {
            return false;
        }
        self.pos += t.len();
        true
    }

    fn nest(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            Err("arithmetic expression too deeply nested".to_string())
        } else {
            Ok(())
        }
    }

    fn comma(&mut self) -> Res {
        let mut v = self.assign()?;
        while self.eat(",") {
            v = self.assign()?;
        }
        Ok(v)
    }

    fn ident(&mut self) -> Option<&str> {
        self.ws();
        let start = self.pos;
        let mut i = start;
        while i < self.s.len()
            && (self.s[i].is_ascii_alphabetic()
                || self.s[i] == b'_'
                || (i > start && self.s[i].is_ascii_digit()))
        {
            i += 1;
        }
        if i == start {
            return None;
        }
        self.pos = i;
        core::str::from_utf8(&self.s[start..i]).ok()
    }

    fn var_value(&mut self, name: &str) -> Res {
        match self.env.get(name) {
            None => Ok(0),
            Some(v) => {
                let t = v.trim();
                if t.is_empty() {
                    return Ok(0);
                }
                if let Some(n) = parse_number(t) {
                    return Ok(n);
                }
                if self.depth >= MAX_DEPTH {
                    return Err("arithmetic expression too deeply nested".to_string());
                }
                // A variable holding an expression is evaluated recursively.
                eval_depth(t, self.env, self.depth + 4)
            }
        }
    }

    fn assign(&mut self) -> Res {
        self.ws();
        let save = self.pos;
        if let Some(name) = self.ident().map(|s| s.to_string()) {
            self.ws();
            const OPS: [&str; 11] = [
                "<<=", ">>=", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "=",
            ];
            for op in OPS {
                if self.peek(op) && !(op == "=" && self.peek("==")) {
                    self.pos += op.len();
                    self.nest()?;
                    let rhs = self.assign()?;
                    self.depth -= 1;
                    let v = if op == "=" {
                        rhs
                    } else {
                        let cur = self.var_value(&name)?;
                        self.binop(&op[..op.len() - 1], cur, rhs)?
                    };
                    if self.skip == 0 {
                        self.env.set(&name, v);
                    }
                    return Ok(v);
                }
            }
        }
        self.pos = save;
        self.ternary()
    }

    fn ternary(&mut self) -> Res {
        let c = self.binary(0)?;
        if self.eat("?") {
            self.nest()?;
            if c == 0 {
                self.skip += 1;
            }
            let a = self.comma()?;
            if c == 0 {
                self.skip -= 1;
            }
            if !self.eat(":") {
                return Err("arithmetic syntax error: expected ':'".to_string());
            }
            if c != 0 {
                self.skip += 1;
            }
            let b = self.ternary()?;
            if c != 0 {
                self.skip -= 1;
            }
            self.depth -= 1;
            Ok(if c != 0 { a } else { b })
        } else {
            Ok(c)
        }
    }

    fn binop(&self, op: &str, a: i64, b: i64) -> Res {
        Ok(match op {
            "+" => a.wrapping_add(b),
            "-" => a.wrapping_sub(b),
            "*" => a.wrapping_mul(b),
            "/" | "%" => {
                if b == 0 {
                    if self.skip > 0 {
                        return Ok(0);
                    }
                    return Err("division by 0".to_string());
                }
                if op == "/" {
                    a.wrapping_div(b)
                } else {
                    a.wrapping_rem(b)
                }
            }
            "<<" => a.wrapping_shl(b as u32),
            ">>" => a.wrapping_shr(b as u32),
            "&" => a & b,
            "|" => a | b,
            "^" => a ^ b,
            "==" => (a == b) as i64,
            "!=" => (a != b) as i64,
            "<" => (a < b) as i64,
            "<=" => (a <= b) as i64,
            ">" => (a > b) as i64,
            ">=" => (a >= b) as i64,
            _ => return Err(format!("unknown arithmetic operator {op}")),
        })
    }

    /// Binary operators by precedence climbing; `min` is the lowest level accepted.
    fn binary(&mut self, min: u8) -> Res {
        // (operator, level, longer operators it must not be confused with)
        const OPS: [(&str, u8, &[&str]); 18] = [
            ("||", 0, &[]),
            ("&&", 1, &[]),
            ("|", 2, &["||", "|="]),
            ("^", 3, &["^="]),
            ("&", 4, &["&&", "&="]),
            ("==", 5, &[]),
            ("!=", 5, &[]),
            ("<=", 6, &[]),
            (">=", 6, &[]),
            ("<", 6, &["<<"]),
            (">", 6, &[">>"]),
            ("<<", 7, &["<<="]),
            (">>", 7, &[">>="]),
            ("+", 8, &["+=", "++"]),
            ("-", 8, &["-=", "--"]),
            ("*", 9, &["*=", "**"]),
            ("/", 9, &["/="]),
            ("%", 9, &["%="]),
        ];
        let mut lhs = self.power()?;
        'outer: loop {
            for (op, level, not) in OPS {
                if level < min || !self.eat_op(op, not) {
                    continue;
                }
                if op == "||" || op == "&&" {
                    let short = (op == "||") == (lhs != 0);
                    if short {
                        self.skip += 1;
                    }
                    let rhs = self.binary(level + 1)?;
                    if short {
                        self.skip -= 1;
                    }
                    lhs = if op == "||" {
                        (lhs != 0 || rhs != 0) as i64
                    } else {
                        (lhs != 0 && rhs != 0) as i64
                    };
                } else {
                    let rhs = self.binary(level + 1)?;
                    lhs = self.binop(op, lhs, rhs)?;
                }
                continue 'outer;
            }
            return Ok(lhs);
        }
    }

    fn power(&mut self) -> Res {
        let base = self.unary()?;
        if self.eat("**") {
            self.nest()?;
            let exp = self.power()?;
            self.depth -= 1;
            if exp < 0 {
                if self.skip > 0 {
                    return Ok(0);
                }
                return Err("exponent less than 0".to_string());
            }
            let mut r: i64 = 1;
            let mut b = base;
            let mut e = exp as u64;
            while e > 0 {
                if e & 1 == 1 {
                    r = r.wrapping_mul(b);
                }
                b = b.wrapping_mul(b);
                e >>= 1;
            }
            Ok(r)
        } else {
            Ok(base)
        }
    }

    fn unary(&mut self) -> Res {
        self.ws();
        self.nest()?;
        let r = self.unary_inner();
        self.depth -= 1;
        r
    }

    fn unary_inner(&mut self) -> Res {
        for op in ["++", "--"] {
            if self.peek(op) {
                self.pos += 2;
                let name = self
                    .ident()
                    .map(|s| s.to_string())
                    .ok_or_else(|| format!("arithmetic syntax error: {op} needs a variable"))?;
                let v = self.var_value(&name)?;
                let v = if op == "++" {
                    v.wrapping_add(1)
                } else {
                    v.wrapping_sub(1)
                };
                if self.skip == 0 {
                    self.env.set(&name, v);
                }
                return Ok(v);
            }
        }
        if self.eat("!") {
            return Ok((self.unary()? == 0) as i64);
        }
        if self.eat("~") {
            return Ok(!self.unary()?);
        }
        if self.eat("-") {
            return Ok(self.unary()?.wrapping_neg());
        }
        if self.eat("+") {
            return self.unary();
        }
        self.primary()
    }

    fn primary(&mut self) -> Res {
        self.ws();
        if self.eat("(") {
            self.nest()?;
            let v = self.comma()?;
            self.depth -= 1;
            if !self.eat(")") {
                return Err("arithmetic syntax error: missing ')'".to_string());
            }
            return Ok(v);
        }
        if self.pos < self.s.len() && self.s[self.pos].is_ascii_digit() {
            let start = self.pos;
            while self.pos < self.s.len()
                && (self.s[self.pos].is_ascii_alphanumeric() || self.s[self.pos] == b'#')
            {
                self.pos += 1;
            }
            let tok = core::str::from_utf8(&self.s[start..self.pos]).unwrap_or("");
            return parse_number(tok).ok_or_else(|| format!("invalid number \"{tok}\""));
        }
        // `$name` survives only when the caller did not expand it; accept it.
        if self.peek("$") {
            self.pos += 1;
        }
        if let Some(name) = self.ident().map(|s| s.to_string()) {
            let v = self.var_value(&name)?;
            self.ws();
            if self.peek("++") || self.peek("--") {
                let inc = self.peek("++");
                self.pos += 2;
                if self.skip == 0 {
                    let nv = if inc {
                        v.wrapping_add(1)
                    } else {
                        v.wrapping_sub(1)
                    };
                    self.env.set(&name, nv);
                }
            }
            return Ok(v);
        }
        if self.pos >= self.s.len() {
            Err("arithmetic syntax error: operand expected".to_string())
        } else {
            Err(format!(
                "arithmetic syntax error near \"{}\"",
                String::from_utf8_lossy(&self.s[self.pos..])
            ))
        }
    }
}

/// Parse a shell integer constant: decimal, `0x` hex, leading-0 octal, `base#digits`.
pub fn parse_number(t: &str) -> Option<i64> {
    let (neg, t) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    if t.is_empty() {
        return None;
    }
    let v = if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        i64::from_str_radix(h, 16).ok()?
    } else if let Some((base, digits)) = t.split_once('#') {
        let b: u32 = base.parse().ok()?;
        if !(2..=36).contains(&b) {
            return None;
        }
        i64::from_str_radix(digits, b).ok()?
    } else if t.len() > 1 && t.starts_with('0') {
        i64::from_str_radix(&t[1..], 8).ok()?
    } else {
        t.parse::<i64>().ok()?
    };
    Some(if neg { v.wrapping_neg() } else { v })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;

    struct Env(BTreeMap<String, String>);
    impl ArithEnv for Env {
        fn get(&self, name: &str) -> Option<String> {
            self.0.get(name).cloned()
        }
        fn set(&mut self, name: &str, value: i64) {
            self.0.insert(name.to_string(), value.to_string());
        }
    }

    fn ev(s: &str) -> Res {
        let mut e = Env(BTreeMap::new());
        e.0.insert("x".into(), "5".into());
        e.0.insert("e".into(), "x+1".into());
        eval(s, &mut e)
    }

    #[test]
    fn basics() {
        assert_eq!(ev("1+2*3"), Ok(7));
        assert_eq!(ev("(1+2)*3"), Ok(9));
        assert_eq!(ev("10/3"), Ok(3));
        assert_eq!(ev("10%3"), Ok(1));
        assert_eq!(ev("-7/2"), Ok(-3));
        assert_eq!(ev("2**10"), Ok(1024));
        assert_eq!(ev("2**3**2"), Ok(512));
        assert_eq!(ev("x*2"), Ok(10));
        assert_eq!(ev("$x*2"), Ok(10));
        assert_eq!(ev("e*2"), Ok(12));
        assert_eq!(ev("undefined+1"), Ok(1));
        assert_eq!(ev("1<2 && 2<3"), Ok(1));
        assert_eq!(ev("1>2 || 0"), Ok(0));
        assert_eq!(ev("1 ? 10 : 20"), Ok(10));
        assert_eq!(ev("0 ? 10 : 20"), Ok(20));
        assert_eq!(ev("0x10 + 010 + 2#101"), Ok(16 + 8 + 5));
        assert_eq!(ev("1<<4 | 1"), Ok(17));
        assert_eq!(ev("~0 & 0xff"), Ok(255));
        assert_eq!(ev("!5"), Ok(0));
        assert_eq!(ev("5 == 5 != 0"), Ok(1));
        assert_eq!(ev(""), Ok(0));
        assert_eq!(ev("  7  "), Ok(7));
        assert_eq!(ev("3 - -2"), Ok(5));
        assert_eq!(ev("1, 2, 3"), Ok(3));
    }

    #[test]
    fn assignment_and_side_effects() {
        let mut e = Env(BTreeMap::new());
        assert_eq!(eval("a = 3", &mut e), Ok(3));
        assert_eq!(eval("a += 4", &mut e), Ok(7));
        assert_eq!(eval("a++", &mut e), Ok(7));
        assert_eq!(eval("++a", &mut e), Ok(9));
        assert_eq!(eval("a--", &mut e), Ok(9));
        assert_eq!(e.0["a"], "8");
        assert_eq!(eval("0 && (a = 100)", &mut e), Ok(0));
        assert_eq!(e.0["a"], "8");
        assert_eq!(eval("1 || (a = 100)", &mut e), Ok(1));
        assert_eq!(e.0["a"], "8");
        assert_eq!(eval("1 ? 1 : (a = 5)", &mut e), Ok(1));
        assert_eq!(e.0["a"], "8");
        assert_eq!(eval("b = a == 8", &mut e), Ok(1));
        assert_eq!(eval("0 && 1/0", &mut e), Ok(0));
    }

    #[test]
    fn errors() {
        assert!(ev("1/0").is_err());
        assert!(ev("1 +").is_err());
        assert!(ev("(1").is_err());
        assert!(ev("1 2").is_err());
        assert!(ev("08").is_err());
        assert!(ev("1 ? 2").is_err());
        let deep = "(".repeat(500) + &")".repeat(500);
        assert!(ev(&deep).is_err());
        let mut e = Env(BTreeMap::new());
        e.0.insert("r".into(), "r+1".into());
        assert!(eval("r", &mut e).is_err());
    }
}
