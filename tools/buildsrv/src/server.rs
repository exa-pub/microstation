//! The HTTP front end: a small blocking HTTP/1.1 server on `std::net` (one thread per
//! connection, bounded), enough for `POST /build`, `GET /api.md`, `GET /m5app.h`, `GET /health`.

use crate::{sdk, BuildError, BuildOutput, BuildRequest, Builder, Lang, Opt};
use base64::Engine as _;
use serde::Deserialize;
use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(30);

/// A parsed request.
struct Request {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    content_type: String,
    accept: String,
    body: Vec<u8>,
}

struct Response {
    status: u16,
    content_type: &'static str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn new(status: u16, content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Response {
            status,
            content_type,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    fn text(status: u16, body: impl Into<String>) -> Self {
        Self::new(
            status,
            "text/plain; charset=utf-8",
            body.into().into_bytes(),
        )
    }

    fn json(status: u16, value: serde_json::Value) -> Self {
        Self::new(status, "application/json", value.to_string().into_bytes())
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() && s.is_char_boundary(i + 1) && s.is_char_boundary(i + 3) => {
                match u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn read_request(stream: &TcpStream, max_body: usize) -> Result<Request, Response> {
    let bad = |m: &str| Response::text(400, format!("bad request: {m}\n"));
    let mut reader = BufReader::new(stream);
    let mut head = Vec::new();
    loop {
        let mut line = Vec::new();
        let n = reader
            .by_ref()
            .take((MAX_HEADER_BYTES - head.len()) as u64 + 1)
            .read_until(b'\n', &mut line)
            .map_err(|_| bad("read error"))?;
        if n == 0 {
            return Err(bad("unexpected end of request"));
        }
        if line == b"\r\n" || line == b"\n" {
            break;
        }
        head.extend_from_slice(&line);
        if head.len() > MAX_HEADER_BYTES {
            return Err(Response::text(413, "request header too large\n"));
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or("").split_whitespace();
    let method = first.next().ok_or_else(|| bad("no method"))?.to_string();
    let target = first.next().ok_or_else(|| bad("no path"))?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect();
    let mut content_length = None;
    let mut chunked = false;
    let mut content_type = String::new();
    let mut accept = String::new();
    let mut expect_continue = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => {
                content_length = Some(value.parse::<usize>().map_err(|_| bad("content-length"))?)
            }
            "transfer-encoding" => chunked = value.to_ascii_lowercase().contains("chunked"),
            "content-type" => content_type = value.to_ascii_lowercase(),
            "accept" => accept = value.to_ascii_lowercase(),
            "expect" => expect_continue = value.eq_ignore_ascii_case("100-continue"),
            _ => {}
        }
    }
    if expect_continue {
        let mut s = stream;
        let _ = s.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
    }
    let too_big = || Response::text(413, format!("request body larger than {max_body} bytes\n"));
    let mut body = Vec::new();
    if chunked {
        loop {
            let mut size_line = String::new();
            reader
                .read_line(&mut size_line)
                .map_err(|_| bad("chunk size"))?;
            let size_text = size_line.trim().split(';').next().unwrap_or("");
            let size = usize::from_str_radix(size_text, 16).map_err(|_| bad("chunk size"))?;
            if body.len() + size > max_body {
                return Err(too_big());
            }
            let start = body.len();
            body.resize(start + size, 0);
            reader
                .read_exact(&mut body[start..])
                .map_err(|_| bad("chunk data"))?;
            let mut crlf = String::new();
            reader.read_line(&mut crlf).map_err(|_| bad("chunk end"))?;
            if size == 0 {
                break;
            }
        }
    } else if let Some(n) = content_length {
        if n > max_body {
            // Swallow a bounded amount of the oversized body so that the client gets to read the
            // answer instead of a connection reset.
            let _ = std::io::copy(
                &mut reader.by_ref().take(n.min(8 << 20) as u64),
                &mut std::io::sink(),
            );
            return Err(too_big());
        }
        body.resize(n, 0);
        reader
            .read_exact(&mut body)
            .map_err(|_| bad("body shorter than content-length"))?;
    }
    Ok(Request {
        method,
        path: path.to_string(),
        query,
        content_type,
        accept,
        body,
    })
}

fn write_response(mut stream: &TcpStream, r: &Response) {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        r.status,
        reason(r.status),
        r.content_type,
        r.body.len()
    );
    for (k, v) in &r.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&r.body);
    let _ = stream.flush();
}

/// JSON form of `POST /build`.
#[derive(Deserialize)]
struct BuildJson {
    source: String,
    #[serde(default)]
    lang: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    opt: Option<String>,
    #[serde(default)]
    mem: Option<serde_json::Value>,
    #[serde(default)]
    stack: Option<serde_json::Value>,
    #[serde(default)]
    format: Option<String>,
}

fn size_value(v: &serde_json::Value, what: &str) -> Result<u32, String> {
    match v {
        serde_json::Value::Number(n) => n
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| format!("bad {what}")),
        serde_json::Value::String(s) => {
            crate::parse_size(s).ok_or_else(|| format!("bad {what} `{s}`"))
        }
        _ => Err(format!("bad {what}")),
    }
}

/// Turns an HTTP request into a build request and the response format (`true`: raw wasm).
fn parse_build(req: &Request) -> Result<(BuildRequest, bool), String> {
    let q = |k: &str| {
        req.query
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    };
    let (source, lang, name, opt, mem, stack, format, json_request);
    if req.content_type.starts_with("application/json") {
        let j: BuildJson =
            serde_json::from_slice(&req.body).map_err(|e| format!("invalid JSON body: {e}"))?;
        mem = j.mem.as_ref().map(|v| size_value(v, "mem")).transpose()?;
        stack = j
            .stack
            .as_ref()
            .map(|v| size_value(v, "stack"))
            .transpose()?;
        (source, lang, name, opt, format) = (j.source, j.lang, j.name, j.opt, j.format);
        json_request = true;
    } else {
        source = String::from_utf8(req.body.clone()).map_err(|_| "source is not UTF-8")?;
        lang = q("lang").map(str::to_string);
        name = q("name").map(str::to_string);
        opt = q("opt").map(str::to_string);
        mem = q("mem")
            .map(|s| crate::parse_size(s).ok_or(format!("bad mem `{s}`")))
            .transpose()?;
        stack = q("stack")
            .map(|s| crate::parse_size(s).ok_or(format!("bad stack `{s}`")))
            .transpose()?;
        format = q("format").map(str::to_string);
        json_request = false;
    }
    let lang = match lang.as_deref() {
        Some(l) => Lang::from_name(l).ok_or(format!("unknown lang `{l}` (rust or c)"))?,
        None => Lang::guess(name.as_deref(), &source),
    };
    let opt = match opt.as_deref() {
        None | Some("size") | Some("z") | Some("s") => Opt::Size,
        Some("speed") | Some("fast") | Some("3") | Some("2") => Opt::Speed,
        Some(o) => return Err(format!("unknown opt `{o}` (size or speed)")),
    };
    let raw = match format.as_deref().or(q("format")) {
        Some("wasm") | Some("raw") | Some("binary") => true,
        Some("json") => false,
        Some(f) => return Err(format!("unknown format `{f}` (json or wasm)")),
        None => {
            if req.accept.contains("application/wasm") {
                true
            } else if req.accept.contains("application/json") {
                false
            } else {
                !json_request
            }
        }
    };
    Ok((
        BuildRequest {
            lang,
            source,
            opt,
            memory: mem,
            stack,
        },
        raw,
    ))
}

fn build_ok(out: &BuildOutput, raw: bool) -> Response {
    if raw {
        let mut r = Response::new(200, "application/wasm", out.wasm.clone());
        r.headers.push(("X-M5-Sha256".into(), out.sha256.clone()));
        r.headers
            .push(("X-M5-Memory".into(), out.memory.bytes.to_string()));
        r.headers
            .push(("X-M5-Cached".into(), (out.cached as u8).to_string()));
        r.headers
            .push(("X-M5-Warnings".into(), out.warnings.len().to_string()));
        return r;
    }
    Response::json(
        200,
        json!({
            "ok": true,
            "wasm": base64::engine::general_purpose::STANDARD.encode(&out.wasm),
            "size": out.wasm.len(),
            "sha256": out.sha256,
            "imports": out.imports,
            "memory": out.memory,
            "manifest": out.manifest,
            "heap_estimate": out.heap_estimate,
            "warnings": out.warnings,
            "cached": out.cached,
            "build_ms": out.build_ms,
        }),
    )
}

fn build_err(e: &BuildError, raw: bool) -> Response {
    let status = match e {
        BuildError::BadRequest(_) => 400,
        BuildError::Failed { .. } => 422,
        BuildError::Busy => 503,
        BuildError::Timeout => 504,
        BuildError::Internal(_) => 500,
    };
    if raw {
        return Response::text(status, e.to_text());
    }
    let (stage, diagnostics) = match e {
        BuildError::Failed { stage, diagnostics } => (*stage, diagnostics.clone()),
        BuildError::BadRequest(_) => ("request", Vec::new()),
        BuildError::Busy => ("busy", Vec::new()),
        BuildError::Timeout => ("timeout", Vec::new()),
        BuildError::Internal(_) => ("internal", Vec::new()),
    };
    Response::json(
        status,
        json!({ "ok": false, "stage": stage, "diagnostics": diagnostics, "text": e.to_text() }),
    )
}

fn route(builder: &Builder, req: &Request) -> Response {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") => Response::json(
            200,
            serde_json::to_value(builder.health()).unwrap_or_default(),
        ),
        ("GET", "/api.md") => Response::new(200, "text/markdown; charset=utf-8", sdk::API_MD),
        ("GET", "/m5app.h") => Response::new(200, "text/plain; charset=utf-8", sdk::C_HEADER),
        ("POST", "/build") => match parse_build(req) {
            Ok((build, raw)) => match builder.build(&build) {
                Ok(out) => build_ok(&out, raw),
                Err(e) => build_err(&e, raw),
            },
            Err(msg) => {
                let raw = !req.content_type.starts_with("application/json");
                build_err(&BuildError::BadRequest(msg), raw)
            }
        },
        (_, "/health" | "/api.md" | "/m5app.h" | "/build") => {
            Response::text(405, "method not allowed\n")
        }
        _ => Response::text(
            404,
            "not found; endpoints: POST /build, GET /api.md, GET /m5app.h, GET /health\n",
        ),
    }
}

fn handle(builder: &Builder, stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    // JSON escaping can at most double the source; leave room for the envelope.
    let max_body = builder.config().max_source_bytes * 2 + 4096;
    let response = match read_request(&stream, max_body) {
        Ok(req) => route(builder, &req),
        Err(r) => r,
    };
    write_response(&stream, &response);
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

/// Serves requests on `listener` until the process exits.
pub fn serve(builder: Arc<Builder>, listener: TcpListener) {
    let active = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        if active.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
            write_response(&stream, &Response::text(503, "too many connections\n"));
            continue;
        }
        active.fetch_add(1, Ordering::SeqCst);
        let (builder, active) = (builder.clone(), active.clone());
        std::thread::spawn(move || {
            handle(&builder, stream);
            active.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// Binds `addr` and serves in a background thread; returns the bound address (for tests and
/// for `--listen 127.0.0.1:0`).
pub fn spawn(builder: Arc<Builder>, addr: &str) -> std::io::Result<std::net::SocketAddr> {
    let listener = TcpListener::bind(addr)?;
    let local = listener.local_addr()?;
    std::thread::spawn(move || serve(builder, listener));
    Ok(local)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_percent() {
        assert_eq!(percent_decode("a%20b+c%2"), "a b c%2");
        assert_eq!(percent_decode("64k"), "64k");
        assert_eq!(percent_decode("%zz%41"), "%zzA");
    }
}
