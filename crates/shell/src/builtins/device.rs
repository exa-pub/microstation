//! Device, network and app commands. Screen, touch, keys, audio and
//! backlight go through the device files under `/dev`; everything else is
//! routed to the embedder's [`ShellEnv`](crate::env::ShellEnv).
// Without the `extra` tier some commands of this file are not in the command table.
#![cfg_attr(not(feature = "extra"), allow(dead_code))]

use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use async_trait::async_trait;
use vfs::{path, OpenFlags};

use super::{copy_stream, opts, Cmd, CmdResult, Stop};
use crate::env::{HttpRequest, HttpSink, SourceLang};
use crate::io::{IoResult, Stream};

/// Write a line to a device file and wait until the device has acted on it.
async fn write_device(c: &Cmd<'_>, dev: &str, text: &str) -> CmdResult {
    let f = match c.vfs().open(dev, OpenFlags::WRITE).await {
        Ok(f) => f,
        Err(e) => return c.fail(&format!("{dev}: {e}")).await,
    };
    if let Err(e) = f.write_all(text.as_bytes()).await {
        let _ = f.close().await;
        return c.fail(&format!("{dev}: {e}")).await;
    }
    match f.close().await {
        Ok(()) => Ok(0),
        Err(e) => c.fail(&format!("{dev}: {e}")).await,
    }
}

/// Copy `src` to `dst` (both absolute paths), closing both properly.
async fn copy_path(c: &Cmd<'_>, src: &str, dst: &str) -> Result<Result<u64, String>, Stop> {
    let s = match c.vfs().open(src, OpenFlags::READ).await {
        Ok(f) => Stream::File(Rc::new(f)),
        Err(e) => return Ok(Err(format!("{src}: {e}"))),
    };
    let d = match c.vfs().open(dst, OpenFlags::CREATE_TRUNC).await {
        Ok(f) => Stream::File(Rc::new(f)),
        Err(e) => return Ok(Err(format!("{dst}: {e}"))),
    };
    let r = copy_stream(&s, &d).await;
    let _ = s.close().await;
    let closed = d.close().await;
    match (r, closed) {
        (Ok(n), Ok(())) => Ok(Ok(n)),
        (Err(Stop::Io(e)), _) => Ok(Err(format!("{e}"))),
        (Err(e), _) => Err(e),
        (_, Err(e)) => Ok(Err(format!("{dst}: {e}"))),
    }
}

fn all_numbers(args: &[String]) -> bool {
    !args.is_empty() && args.iter().all(|a| a.parse::<u32>().is_ok())
}

pub(crate) async fn screenshot(c: &Cmd<'_>) -> CmdResult {
    let target = c
        .args
        .get(1)
        .map(|s| s.as_str())
        .unwrap_or("/tmp/screenshot.png");
    let dst = c.path(target);
    let src = if dst.ends_with(".bmp") {
        "/dev/screen.bmp"
    } else if dst.ends_with(".raw") || dst.ends_with(".rgb565") {
        "/dev/screen.raw"
    } else {
        "/dev/screen.png"
    };
    match copy_path(c, src, &dst).await? {
        Ok(n) => {
            c.out(&format!("{dst} ({n} bytes)\n")).await?;
            Ok(0)
        }
        Err(m) => c.fail(&m).await,
    }
}

pub(crate) async fn tap(c: &Cmd<'_>) -> CmdResult {
    let a = &c.args[1..];
    if !(a.len() == 2 || a.len() == 3) || !all_numbers(a) {
        return c.usage("usage: tap X Y [MS]").await;
    }
    write_device(c, "/dev/touch", &format!("{}\n", a.join(" "))).await
}

pub(crate) async fn swipe(c: &Cmd<'_>) -> CmdResult {
    let a = &c.args[1..];
    if !(a.len() == 4 || a.len() == 5) || !all_numbers(a) {
        return c.usage("usage: swipe X1 Y1 X2 Y2 [MS]").await;
    }
    write_device(c, "/dev/touch", &format!("{}\n", a.join(" "))).await
}

pub(crate) async fn key(c: &Cmd<'_>) -> CmdResult {
    let a = &c.args[1..];
    let ok = matches!(
        a.first().map(|s| s.to_ascii_uppercase()).as_deref(),
        Some("A" | "B" | "C")
    ) && (a.len() == 1 || (a.len() == 2 && a[1].parse::<u32>().is_ok()));
    if !ok {
        return c.usage("usage: key A|B|C [MS]").await;
    }
    write_device(c, "/dev/keys", &format!("{}\n", a.join(" "))).await
}

pub(crate) async fn backlight(c: &Cmd<'_>) -> CmdResult {
    match c.args.get(1) {
        None => super::sys::proc_cat(c, "/dev/backlight").await,
        Some(v) => match v.trim_end_matches('%').parse::<u32>() {
            Ok(n) if n <= 100 => write_device(c, "/dev/backlight", &format!("{n}\n")).await,
            _ => c.usage("usage: backlight [0-100]").await,
        },
    }
}

pub(crate) async fn play(c: &Cmd<'_>) -> CmdResult {
    let file = match c.args.get(1) {
        Some(f) => f,
        None => return c.usage("usage: play FILE.wav | -").await,
    };
    let src = match c.open_input(file).await {
        Ok(s) => s,
        Err(e) => return c.fail(&format!("{file}: {e}")).await,
    };
    let dst = match c.vfs().open("/dev/speaker", OpenFlags::WRITE).await {
        Ok(f) => Stream::File(Rc::new(f)),
        Err(e) => return c.fail(&format!("/dev/speaker: {e}")).await,
    };
    let r = copy_stream(&src, &dst).await;
    if file != "-" {
        let _ = src.close().await;
    }
    // Closing waits until playback has finished.
    let closed = dst.close().await;
    match (r, closed) {
        (Ok(_), Ok(())) => Ok(0),
        (Err(Stop::Io(e)), _) => {
            c.fail(&format!(
                "{file}: {e} (WAV PCM 8/16-bit or raw PCM16 16 kHz expected)"
            ))
            .await
        }
        (Err(e), _) => Err(e),
        (_, Err(e)) => c.fail(&format!("/dev/speaker: {e}")).await,
    }
}

pub(crate) async fn rec(c: &Cmd<'_>) -> CmdResult {
    // Accept both `rec FILE SECONDS` and arecord's `-d SECONDS FILE`.
    let mut file: Option<&String> = None;
    let mut secs: Option<&String> = None;
    let mut i = 1;
    while i < c.args.len() {
        let a = &c.args[i];
        if a == "-d" {
            i += 1;
            secs = c.args.get(i);
        } else if a.starts_with('-') && a.len() > 1 {
            // Other arecord options (-f, -r, -c) are ignored: the format is fixed.
            if matches!(a.as_str(), "-f" | "-r" | "-c" | "-t") {
                i += 1;
            }
        } else if file.is_none() {
            file = Some(a);
        } else {
            secs = Some(a);
        }
        i += 1;
    }
    let (file, secs) = match (file, secs) {
        (Some(f), Some(s))
            if s.trim_end_matches('s')
                .parse::<f32>()
                .is_ok_and(|v| v > 0.0) =>
        {
            (f, s)
        }
        _ => return c.usage("usage: rec FILE.wav SECONDS").await,
    };
    let st = write_device(c, "/dev/mic.wav", &format!("{secs}\n")).await?;
    if st != 0 {
        return Ok(st);
    }
    let dst = c.path(file);
    match copy_path(c, "/dev/mic.wav", &dst).await? {
        Ok(n) => {
            c.out(&format!("{dst} ({n} bytes)\n")).await?;
            Ok(0)
        }
        Err(m) => c.fail(&m).await,
    }
}

pub(crate) async fn tone(c: &Cmd<'_>) -> CmdResult {
    let hz = c.args.get(1).and_then(|a| a.parse::<u32>().ok());
    let ms = match c.args.get(2) {
        Some(a) => a.parse::<u32>().ok(),
        None => Some(200),
    };
    match (hz, ms) {
        (Some(hz), Some(ms)) if (20..=20_000).contains(&hz) && ms <= 60_000 => {
            match c.sh.core.env.tone(hz, ms).await {
                Ok(()) => Ok(0),
                Err(e) => c.fail(&e.0).await,
            }
        }
        _ => {
            c.usage("usage: tone HZ [MS]   (20-20000 Hz, up to 60000 ms)")
                .await
        }
    }
}

pub(crate) async fn say(c: &Cmd<'_>) -> CmdResult {
    let text = c.args[1..].join(" ");
    if text.trim().is_empty() {
        return c.usage("usage: say TEXT...").await;
    }
    match c.sh.core.env.say(&text).await {
        Ok(()) => Ok(0),
        Err(e) => c.fail(&e.0).await,
    }
}

pub(crate) async fn vibrate(c: &Cmd<'_>) -> CmdResult {
    let ms = match c.args.get(1) {
        Some(a) => a.parse::<u32>().ok(),
        None => Some(200),
    };
    match ms {
        Some(ms) if ms <= 10_000 => match c.sh.core.env.vibrate(ms).await {
            Ok(()) => Ok(0),
            Err(e) => c.fail(&e.0).await,
        },
        _ => c.usage("usage: vibrate [MS]   (up to 10000)").await,
    }
}

pub(crate) async fn notify(c: &Cmd<'_>) -> CmdResult {
    let text = c.args[1..].join(" ");
    if text.trim().is_empty() {
        return c.usage("usage: notify TEXT...").await;
    }
    match c.sh.core.env.notify(&text).await {
        Ok(()) => Ok(0),
        Err(e) => c.fail(&e.0).await,
    }
}

pub(crate) async fn wifi(c: &Cmd<'_>) -> CmdResult {
    match c.args.get(1).map(|s| s.as_str()) {
        None | Some("status") => super::sys::proc_cat(c, "/proc/wifi").await,
        Some("scan") => {
            let mut out = c.io.stdout.clone();
            match c.sh.core.env.wifi_scan(&mut out).await {
                Ok(()) => Ok(0),
                Err(e) => c.fail(&e.0).await,
            }
        }
        Some(_) => {
            c.usage("usage: wifi status | scan   (the network is chosen on the device screen)")
                .await
        }
    }
}

struct CurlSink {
    out: Stream,
    include: bool,
    fail: bool,
    status: u16,
    bytes: u64,
    suppress: bool,
}

#[async_trait(?Send)]
impl HttpSink for CurlSink {
    async fn head(&mut self, status: u16, headers: &[(String, String)]) -> IoResult<()> {
        self.status = status;
        self.suppress = self.fail && status >= 400;
        if self.include && !self.suppress {
            let mut h = format!("HTTP/1.1 {status}\r\n");
            for (k, v) in headers {
                h.push_str(&format!("{k}: {v}\r\n"));
            }
            h.push_str("\r\n");
            self.out.write_all(h.as_bytes()).await?;
        }
        Ok(())
    }

    async fn body(&mut self, chunk: &[u8]) -> IoResult<()> {
        if self.suppress {
            return Ok(());
        }
        self.bytes += chunk.len() as u64;
        self.out.write_all(chunk).await
    }
}

fn url_basename(url: &str) -> String {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    let after_scheme = no_query.split_once("://").map_or(no_query, |(_, r)| r);
    match after_scheme.split_once('/') {
        Some((_, p)) => {
            let b = path::basename(p);
            if b.is_empty() {
                "index.html".to_string()
            } else {
                b.to_string()
            }
        }
        None => "index.html".to_string(),
    }
}

pub(crate) async fn curl(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(
        c,
        "sSLfiIkvgGNnq#46X:H:d:o:Ou:A:e:m:w:T:F:b:c:x:C:",
        &[
            "silent",
            "show-error",
            "location",
            "fail",
            "include",
            "head",
            "insecure",
            "verbose",
            "compressed",
            "request=",
            "header=",
            "data=",
            "data-raw=",
            "data-binary=",
            "data-ascii=",
            "data-urlencode=",
            "json=",
            "output=",
            "remote-name",
            "user=",
            "user-agent=",
            "referer=",
            "max-time=",
            "connect-timeout=",
            "write-out=",
            "upload-file=",
            "form=",
            "retry=",
            "retry-delay=",
            "url=",
            "fail-with-body",
            "no-progress-meter",
            "http1.1",
            "globoff",
            "no-buffer"
        ]
    );
    if o.has('F') || o.has_long("form") || o.has_long("data-urlencode") {
        return c.fail("multipart forms and --data-urlencode are not supported; send a body with -d or --data-binary @file").await;
    }
    let url = match o.args.first().map(|s| s.as_str()).or(o.long_val("url")) {
        Some(u) => u.to_string(),
        None => return c.usage("no URL specified").await,
    };
    if o.args.len() > 1 {
        return c.fail("only one URL per invocation is supported").await;
    }
    let url = if url.contains("://") {
        url
    } else {
        format!("http://{url}")
    };
    let silent = o.has('s') || o.has_long("silent");
    let show_error = !silent || o.has('S') || o.has_long("show-error");
    let mut headers: Vec<(String, String)> = Vec::new();
    for h in o.vals('H').into_iter().chain(o.long_vals("header")) {
        match h.split_once(':') {
            Some((k, v)) => headers.push((k.trim().to_string(), v.trim().to_string())),
            None => {
                return c
                    .fail(&format!("bad header '{h}' (expected 'Name: value')"))
                    .await
            }
        }
    }
    let has_header = |headers: &[(String, String)], name: &str| {
        headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
    };
    if let Some(ua) = o.val('A').or(o.long_val("user-agent")) {
        headers.push(("User-Agent".to_string(), ua.to_string()));
    }
    if let Some(r) = o.val('e').or(o.long_val("referer")) {
        headers.push(("Referer".to_string(), r.to_string()));
    }
    if let Some(u) = o.val('u').or(o.long_val("user")) {
        headers.push((
            "Authorization".to_string(),
            format!("Basic {}", super::text::base64_encode(u.as_bytes())),
        ));
    }
    // Request body: literal data, @file, or an uploaded file.
    let mut data: Vec<&str> = o.vals('d');
    for l in ["data", "data-raw", "data-binary", "data-ascii"] {
        data.extend(o.long_vals(l));
    }
    let json = o.long_val("json");
    if let Some(j) = json {
        data.push(j);
        if !has_header(&headers, "content-type") {
            headers.push(("Content-Type".to_string(), "application/json".to_string()));
        }
        if !has_header(&headers, "accept") {
            headers.push(("Accept".to_string(), "application/json".to_string()));
        }
    }
    let upload = o.val('T').or(o.long_val("upload-file"));
    let mut body = Stream::Null;
    let mut body_len: Option<u64> = None;
    let mut body_file: Option<Stream> = None;
    let file_arg = match (upload, data.as_slice()) {
        (Some(f), _) => Some(f),
        (None, [one]) if one.starts_with('@') && !o.has_long("data-raw") => Some(&one[1..]),
        _ => None,
    };
    if let Some(f) = file_arg {
        if f == "-" {
            // Unknown length: collect stdin (bounded).
            let limit = c.limits().capture_max;
            let mut all = Vec::new();
            let mut buf = [0u8; 256];
            loop {
                let n = c.io.stdin.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                if all.len() + n > limit {
                    return c
                        .fail(&format!(
                            "request body from stdin exceeds {limit} bytes; use @file"
                        ))
                        .await;
                }
                all.extend_from_slice(&buf[..n]);
            }
            body_len = Some(all.len() as u64);
            body = Stream::bytes(all);
        } else {
            let abs = c.path(f);
            let size = match c.vfs().stat(&abs).await {
                Ok(m) => m.size,
                Err(e) => return c.fail(&format!("{f}: {e}")).await,
            };
            match c.vfs().open(&abs, OpenFlags::READ).await {
                Ok(file) => {
                    let s = Stream::File(Rc::new(file));
                    body_file = Some(s.clone());
                    body = s;
                    body_len = Some(size);
                }
                Err(e) => return c.fail(&format!("{f}: {e}")).await,
            }
        }
    } else if !data.is_empty() {
        let joined = data.join("&").into_bytes();
        body_len = Some(joined.len() as u64);
        body = Stream::bytes(joined);
    }
    let head_only = o.has('I') || o.has_long("head");
    let method = match o.val('X').or(o.long_val("request")) {
        Some(m) => m.to_ascii_uppercase(),
        None if head_only => "HEAD".to_string(),
        None if upload.is_some() => "PUT".to_string(),
        None if body_len.is_some() => "POST".to_string(),
        None => "GET".to_string(),
    };
    if body_len.is_some() && upload.is_none() && !has_header(&headers, "content-type") {
        headers.push((
            "Content-Type".to_string(),
            "application/x-www-form-urlencoded".to_string(),
        ));
    }
    // Where the response goes.
    let out_file = if o.has('O') || o.has_long("remote-name") {
        Some(url_basename(&url))
    } else {
        o.val('o').or(o.long_val("output")).map(|s| s.to_string())
    };
    let mut opened: Option<Stream> = None;
    let out = match out_file.as_deref() {
        None | Some("-") => c.io.stdout.clone(),
        Some("/dev/null") => Stream::Null,
        Some(f) => match c.vfs().open(&c.path(f), OpenFlags::CREATE_TRUNC).await {
            Ok(file) => {
                let s = Stream::File(Rc::new(file));
                opened = Some(s.clone());
                s
            }
            Err(e) => {
                c.err(&format!("curl: (23) Failed to open '{f}': {e}\n"))
                    .await;
                return Ok(23);
            }
        },
    };
    let timeout_secs = o
        .val('m')
        .or(o.long_val("max-time"))
        .and_then(|v| v.parse::<f32>().ok())
        .map_or(0, |v| v as u32);
    let req = HttpRequest {
        method: &method,
        url: &url,
        headers: &headers,
        body_len,
        follow_redirects: o.has('L') || o.has_long("location"),
        timeout_secs,
        insecure: o.has('k') || o.has_long("insecure"),
    };
    let mut sink = CurlSink {
        out,
        include: o.has('i') || o.has_long("include") || head_only,
        fail: o.has('f') || o.has_long("fail"),
        status: 0,
        bytes: 0,
        suppress: false,
    };
    let r = c.sh.core.env.http(&req, &mut body, &mut sink).await;
    if let Some(f) = body_file {
        let _ = f.close().await;
    }
    let CurlSink {
        status, bytes, out, ..
    } = sink;
    drop(out);
    if let Some(f) = opened {
        if let Err(e) = f.close().await {
            c.err(&format!("curl: (23) Failure writing output: {e}\n"))
                .await;
            return Ok(23);
        }
    }
    if let Err(e) = r {
        if show_error {
            c.err(&format!("curl: (7) {}\n", e.0)).await;
        }
        return Ok(7);
    }
    if let Some(w) = o.val('w').or(o.long_val("write-out")) {
        let text = w
            .replace("%{http_code}", &format!("{status:03}"))
            .replace("%{response_code}", &format!("{status:03}"))
            .replace("%{size_download}", &bytes.to_string())
            .replace("%{url_effective}", &url)
            .replace("\\n", "\n")
            .replace("\\t", "\t");
        c.out(&text).await?;
    }
    if (o.has('f') || o.has_long("fail")) && status >= 400 {
        if show_error {
            c.err(&format!(
                "curl: (22) The requested URL returned error: {status}\n"
            ))
            .await;
        }
        return Ok(22);
    }
    Ok(0)
}

pub(crate) async fn wget(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(
        c,
        "qO:cnvS",
        &[
            "quiet",
            "output-document=",
            "no-check-certificate",
            "header=",
            "timeout=",
            "tries=",
            "continue",
            "no-verbose",
            "show-progress"
        ]
    );
    let url = match o.args.first() {
        Some(u) => u.clone(),
        None => return c.usage("missing URL").await,
    };
    let url = if url.contains("://") {
        url
    } else {
        format!("http://{url}")
    };
    let quiet = o.has('q') || o.has_long("quiet");
    let target = o
        .val('O')
        .or(o.long_val("output-document"))
        .map(|s| s.to_string())
        .unwrap_or_else(|| url_basename(&url));
    let mut headers: Vec<(String, String)> = Vec::new();
    for h in o.long_vals("header") {
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let mut opened: Option<Stream> = None;
    let out = if target == "-" {
        c.io.stdout.clone()
    } else {
        match c
            .vfs()
            .open(&c.path(&target), OpenFlags::CREATE_TRUNC)
            .await
        {
            Ok(f) => {
                let s = Stream::File(Rc::new(f));
                opened = Some(s.clone());
                s
            }
            Err(e) => return c.fail(&format!("{target}: {e}")).await,
        }
    };
    let req = HttpRequest {
        method: "GET",
        url: &url,
        headers: &headers,
        body_len: None,
        follow_redirects: true,
        timeout_secs: o
            .long_val("timeout")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
        insecure: o.has_long("no-check-certificate"),
    };
    let mut sink = CurlSink {
        out,
        include: false,
        fail: true,
        status: 0,
        bytes: 0,
        suppress: false,
    };
    let mut body = Stream::Null;
    let r = c.sh.core.env.http(&req, &mut body, &mut sink).await;
    let CurlSink {
        status, bytes, out, ..
    } = sink;
    drop(out);
    if let Some(f) = opened {
        if let Err(e) = f.close().await {
            return c.fail(&format!("{target}: {e}")).await;
        }
    }
    let failed = match r {
        Err(e) => Some((4, e.0)),
        Ok(()) if status >= 400 => Some((8, format!("server returned error: HTTP {status}"))),
        Ok(()) => None,
    };
    if let Some((code, msg)) = failed {
        if target != "-" {
            let _ = c.vfs().remove(&c.path(&target)).await;
        }
        c.err(&format!("wget: {msg}\n")).await;
        return Ok(code);
    }
    if !quiet && target != "-" {
        c.err(&format!("'{target}' saved [{bytes}]\n")).await;
    }
    Ok(0)
}

pub(crate) async fn build(c: &Cmd<'_>) -> CmdResult {
    let o = opts!(c, "o:", &["output="]);
    let src = match o.args.as_slice() {
        [s] => s.clone(),
        _ => return c.usage("usage: build SRC.rs|SRC.c [-o OUT.wasm]").await,
    };
    let lang = if src.ends_with(".rs") {
        SourceLang::Rust
    } else if src.ends_with(".c") {
        SourceLang::C
    } else {
        return c
            .fail(&format!("{src}: unknown source type (expected .rs or .c)"))
            .await;
    };
    let src_abs = c.path(&src);
    let out_abs = match o.val('o').or(o.long_val("output")) {
        Some(p) => c.path(p),
        None => {
            let stem = src_abs
                .rsplit_once('.')
                .map_or(src_abs.as_str(), |(s, _)| s);
            format!("{stem}.wasm")
        }
    };
    let input = match c.vfs().open(&src_abs, OpenFlags::READ).await {
        Ok(f) => Stream::File(Rc::new(f)),
        Err(e) => return c.fail(&format!("{src}: {e}")).await,
    };
    // Build into a temporary file so a failed build keeps the old module.
    let tmp = format!("{out_abs}.build~");
    let output = match c.vfs().open(&tmp, OpenFlags::CREATE_TRUNC).await {
        Ok(f) => Stream::File(Rc::new(f)),
        Err(e) => {
            let _ = input.close().await;
            return c.fail(&format!("{out_abs}: {e}")).await;
        }
    };
    let name = path::basename(&src_abs).to_string();
    let (mut i2, mut o2, mut log) = (input.clone(), output.clone(), c.io.stderr.clone());
    let r =
        c.sh.core
            .env
            .build(&name, lang, &mut i2, &mut o2, &mut log)
            .await;
    drop(i2);
    drop(o2);
    let _ = input.close().await;
    let closed = output.close().await;
    match (r, closed) {
        (Ok(true), Ok(())) => {
            if let Err(e) = c.vfs().rename(&tmp, &out_abs).await {
                let _ = c.vfs().remove(&tmp).await;
                return c.fail(&format!("{out_abs}: {e}")).await;
            }
            let size = c.vfs().stat(&out_abs).await.map(|m| m.size).unwrap_or(0);
            c.out(&format!("{out_abs} ({size} bytes)\n")).await?;
            Ok(0)
        }
        (Ok(true), Err(e)) => {
            let _ = c.vfs().remove(&tmp).await;
            c.fail(&format!("{out_abs}: {e}")).await
        }
        (Ok(false), _) => {
            let _ = c.vfs().remove(&tmp).await;
            c.err("build: failed (see the compiler messages above)\n")
                .await;
            Ok(1)
        }
        (Err(e), _) => {
            let _ = c.vfs().remove(&tmp).await;
            c.fail(&e.0).await
        }
    }
}

/// Run a wasm app in the foreground until it exits.
pub(crate) async fn run_app(c: &Cmd<'_>, abs: &str, args: &[String]) -> CmdResult {
    let mut out = c.io.stdout.clone();
    match c.sh.core.env.app_run(abs, args, &mut out).await {
        Ok(code) => Ok(code),
        Err(e) => {
            c.err(&format!("run: {abs}: {}\n", e.0)).await;
            Ok(126)
        }
    }
}

pub(crate) async fn run(c: &Cmd<'_>) -> CmdResult {
    let app = match c.args.get(1) {
        Some(a) => a,
        None => return c.usage("usage: run APP.wasm [args...]").await,
    };
    let abs = c.path(app);
    match c.vfs().stat(&abs).await {
        Ok(m) if m.is_file() => {}
        Ok(_) => return c.fail(&format!("{app}: not a file")).await,
        Err(e) => return c.fail(&format!("{app}: {e}")).await,
    }
    run_app(c, &abs, &c.args[2..]).await
}

pub(crate) async fn stop(c: &Cmd<'_>) -> CmdResult {
    let app = match c.args.get(1) {
        Some(a) => a,
        None => return c.usage("usage: stop APP").await,
    };
    match c.sh.core.env.app_stop(app).await {
        Ok(()) => Ok(0),
        Err(e) => c.fail(&e.0).await,
    }
}

pub(crate) async fn home(c: &Cmd<'_>) -> CmdResult {
    match (c.args.get(1).map(|s| s.as_str()), c.args.get(2)) {
        (Some("set"), Some(app)) => {
            let abs = c.path(app);
            let is_file = c.vfs().stat(&abs).await.is_ok_and(|m| m.is_file());
            // the built-in home screen by any of its names (unless a file is called that)
            let builtin =
                !is_file && matches!(app.as_str(), "default" | "clock" | "none" | "builtin");
            if !builtin && !is_file {
                return c.fail(&format!("{app}: No such file")).await;
            }
            let target = if builtin { String::new() } else { abs };
            match c.sh.core.env.home_set(&target).await {
                Ok(()) => Ok(0),
                Err(e) => c.fail(&e.0).await,
            }
        }
        (Some("show"), None) | (None, None) => match c.sh.core.env.home_get().await {
            Ok(p) => {
                let shown = if p.is_empty() {
                    "default (built-in home screen)"
                } else {
                    &p
                };
                c.out(&format!("{shown}\n")).await?;
                Ok(0)
            }
            Err(e) => c.fail(&e.0).await,
        },
        _ => {
            c.usage("usage: home set APP.wasm | home set clock | home show")
                .await
        }
    }
}
