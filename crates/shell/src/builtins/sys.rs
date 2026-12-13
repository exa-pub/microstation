//! System information commands: date, uname, hostname, whoami, id, uptime,
//! reboot, and the `/proc`-backed ones (free, battery, apps).

use alloc::format;
use alloc::string::{String, ToString};

use embassy_time::Instant;

use super::{civil_from_unix, copy_stream, opts, Cmd, CmdResult};
use crate::arith::parse_number;

const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

fn format_date(fmt: &str, unix: u64) -> String {
    let (y, mo, d, h, mi, s) = civil_from_unix(unix);
    let wday = ((unix / 86400 + 4) % 7) as usize;
    let yday = {
        const CUM: [u32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
        let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
        CUM[(mo - 1) as usize] + d + if leap && mo > 2 { 1 } else { 0 }
    };
    let mut out = String::new();
    let mut chars = fmt.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let mut f = chars.next();
        // Padding flags (%-d, %_d, %0d): only `-` changes anything here.
        let mut no_pad = false;
        while let Some(x @ ('-' | '_' | '0' | '^')) = f {
            if x == '-' {
                no_pad = true;
            }
            f = chars.next();
        }
        let num = |v: u32, w: usize| -> String {
            if no_pad {
                v.to_string()
            } else {
                format!("{v:0w$}")
            }
        };
        match f {
            Some('Y') => out.push_str(&y.to_string()),
            Some('C') => out.push_str(&format!("{:02}", y / 100)),
            Some('y') => out.push_str(&format!("{:02}", y % 100)),
            Some('m') => out.push_str(&num(mo, 2)),
            Some('d') => out.push_str(&num(d, 2)),
            Some('e') => out.push_str(&format!("{d:>2}")),
            Some('H') => out.push_str(&num(h, 2)),
            Some('I') => out.push_str(&num(if h % 12 == 0 { 12 } else { h % 12 }, 2)),
            Some('M') => out.push_str(&num(mi, 2)),
            Some('S') => out.push_str(&num(s, 2)),
            Some('p') => out.push_str(if h < 12 { "AM" } else { "PM" }),
            Some('s') => out.push_str(&unix.to_string()),
            Some('N') => out.push_str("000000000"),
            Some('j') => out.push_str(&num(yday, 3)),
            Some('u') => out.push_str(&(if wday == 0 { 7 } else { wday }).to_string()),
            Some('w') => out.push_str(&wday.to_string()),
            Some('a') => out.push_str(&DAYS[wday][..3]),
            Some('A') => out.push_str(DAYS[wday]),
            Some('b') | Some('h') => out.push_str(&MONTHS[(mo - 1) as usize][..3]),
            Some('B') => out.push_str(MONTHS[(mo - 1) as usize]),
            Some('Z') => out.push_str("UTC"),
            Some('z') => out.push_str("+0000"),
            Some('F') => out.push_str(&format!("{y:04}-{mo:02}-{d:02}")),
            Some('T') => out.push_str(&format!("{h:02}:{mi:02}:{s:02}")),
            Some('R') => out.push_str(&format!("{h:02}:{mi:02}")),
            Some('D') => out.push_str(&format!("{mo:02}/{d:02}/{:02}", y % 100)),
            Some('c') => out.push_str(&format_date("%a %b %e %H:%M:%S %Y", unix)),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('%') => out.push('%'),
            Some(o) => {
                out.push('%');
                out.push(o);
            }
            None => out.push('%'),
        }
    }
    out
}

pub(crate) async fn date(c: &Cmd<'_>) -> CmdResult {
    let mut fmt = "%a %b %e %H:%M:%S %Z %Y".to_string();
    let mut unix = c.sh.core.env.unix_time();
    let mut i = 1;
    while i < c.args.len() {
        let a = c.args[i].as_str();
        if let Some(f) = a.strip_prefix('+') {
            fmt = f.to_string();
        } else if a == "-u" || a == "--utc" || a == "--universal" {
        } else if a == "-I" || a.starts_with("--iso-8601") || a.starts_with("-I") {
            fmt = if a.ends_with("seconds") {
                "%Y-%m-%dT%H:%M:%S+00:00".to_string()
            } else {
                "%Y-%m-%d".to_string()
            };
        } else if a == "-R" || a == "--rfc-email" {
            fmt = "%a, %d %b %Y %H:%M:%S %z".to_string();
        } else if a == "-d" || a == "--date" || a.starts_with("--date=") {
            let v = match a.strip_prefix("--date=") {
                Some(v) => v.to_string(),
                None => {
                    i += 1;
                    c.args.get(i).cloned().unwrap_or_default()
                }
            };
            match v.strip_prefix('@').and_then(parse_number) {
                Some(n) if n >= 0 => unix = n as u64,
                _ if v == "now" => {}
                _ => {
                    return c
                        .fail(&format!(
                            "invalid date '{v}' (only -d @SECONDS is supported)"
                        ))
                        .await
                }
            }
        } else {
            return c.usage(&format!("invalid argument '{a}'")).await;
        }
        i += 1;
    }
    let mut line = format_date(&fmt, unix);
    line.push('\n');
    c.out(&line).await?;
    Ok(0)
}

pub(crate) async fn uname(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "asnrvmpio", &["all"]);
    let host = c.sh.core.env.hostname();
    let ver = c.sh.core.env.version();
    let fields = [
        ('s', "MicroStation".to_string()),
        ('n', host),
        ('r', ver),
        ('v', "emulated-shell (no OS, see /README.md)".to_string()),
        ('m', c.sh.core.env.machine()),
        ('o', c.sh.core.env.board()),
    ];
    let all = o.has('a') || o.has_long("all");
    let none = !fields.iter().any(|(f, _)| o.has(*f)) && !o.has('p') && !o.has('i') && !all;
    let mut parts = alloc::vec::Vec::new();
    for (f, v) in &fields {
        if all || o.has(*f) || (none && *f == 's') {
            parts.push(v.as_str());
        }
    }
    c.out(&format!("{}\n", parts.join(" "))).await?;
    Ok(0)
}

pub(crate) async fn hostname(c: &Cmd<'_>) -> CmdResult {
    if c.args.len() > 1 && !c.args[1].starts_with('-') {
        return c
            .fail("the host name cannot be changed from the shell")
            .await;
    }
    c.out(&format!("{}\n", c.sh.core.env.hostname())).await?;
    Ok(0)
}

pub(crate) async fn whoami(c: &Cmd<'_>) -> CmdResult {
    c.out("root\n").await?;
    Ok(0)
}

pub(crate) async fn id(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "ugnGr", &[]);
    let line = if o.has('u') || o.has('g') || o.has('G') {
        if o.has('n') {
            "root\n"
        } else {
            "0\n"
        }
    } else {
        "uid=0(root) gid=0(root) groups=0(root)\n"
    };
    c.out(line).await?;
    Ok(0)
}

/// Print a `/proc` file (free, battery, apps).
pub(crate) async fn proc_cat(c: &Cmd<'_>, file: &str) -> CmdResult {
    match c.open_input(file).await {
        Ok(src) => {
            copy_stream(&src, &c.io.stdout).await?;
            let _ = src.close().await;
            Ok(0)
        }
        Err(e) => c.fail(&format!("{file}: {e}")).await,
    }
}

pub(crate) async fn uptime(c: &Cmd<'_>) -> CmdResult {
    let up = Instant::now().duration_since(c.sh.core.boot).as_secs();
    let now = c.sh.core.env.unix_time();
    let (_, _, _, h, m, s) = civil_from_unix(now);
    let days = up / 86400;
    let mut line = format!(" {h:02}:{m:02}:{s:02} up ");
    if days > 0 {
        line.push_str(&format!("{days} day{}, ", if days == 1 { "" } else { "s" }));
    }
    line.push_str(&format!(
        "{:2}:{:02},  0 users,  load average: 0.00, 0.00, 0.00\n",
        (up / 3600) % 24,
        (up / 60) % 60
    ));
    c.out(&line).await?;
    Ok(0)
}

pub(crate) async fn reboot(c: &Cmd<'_>) -> CmdResult {
    if c.name() != "reboot" {
        return c
            .fail("the device cannot be powered off from the shell; use `reboot` to restart it")
            .await;
    }
    match c.sh.core.env.reboot().await {
        Ok(()) => {
            c.out("rebooting\n").await?;
            Ok(0)
        }
        Err(e) => c.fail(&e.0).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        // 2026-12-09 01:22:33 UTC, a Wednesday.
        let t = 1_796_779_353;
        assert_eq!(
            format_date("%a %b %e %H:%M:%S %Z %Y", t),
            "Wed Dec  9 01:22:33 UTC 2026"
        );
        assert_eq!(format_date("%F %T", t), "2026-12-09 01:22:33");
        assert_eq!(
            format_date("%Y%m%d-%H%M%S %s %j %u", t),
            "20261209-012233 1796779353 343 3"
        );
        assert_eq!(
            format_date("%-d/%-m %A %B %I%p %%", t),
            "9/12 Wednesday December 01AM %"
        );
        assert_eq!(format_date("%F", 0), "1970-01-01");
        assert_eq!(format_date("%a", 0), "Thu");
        assert_eq!(format_date("%F %j", 951_782_400), "2000-02-29 060");
    }
}
