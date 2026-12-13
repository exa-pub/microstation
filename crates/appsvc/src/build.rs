//! The build client behind the shell's `build`: source → build server → `.wasm`.
//!
//! A developer's convenience: the product has no build server (the bot compiles on its own
//! computer with the SDK from [`crate::SDK_URL`]), and without one `build` only says so.
//!
//! One `POST <url>/build?lang=..&name=..&format=wasm` with the source as the body, streamed
//! from the source file (chunked, no length known in advance). `200` answers with the module,
//! which is streamed into the output and checked on the way out with `apprt::inspect` against
//! the device's limits; anything else answers with plain text: the compiler diagnostics,
//! already trimmed for a language model by the server (see `tools/buildsrv/README.md`).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Write as _;

use embassy_time::{with_timeout, Duration, Instant};
use shell::{ByteSink, ByteSource, EnvError, EnvResult, IoError, SourceLang};

use crate::manager::{Service, KEY_BUILD_URL};
use crate::platform::{
    BodySource, HttpClient, HttpError, HttpRequest, HttpResponse, Platform, Settings,
};

/// Feeds the request body from the shell's byte source, bounded.
struct SourceBody<'s> {
    src: &'s mut dyn ByteSource,
    sent: usize,
    max: usize,
    too_big: bool,
    failed: Option<IoError>,
}

impl BodySource for SourceBody<'_> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, HttpError> {
        match self.src.read(buf).await {
            Ok(n) => {
                self.sent += n;
                if self.sent > self.max {
                    self.too_big = true;
                    return Err(HttpError::Protocol);
                }
                Ok(n)
            }
            Err(e) => {
                self.failed = Some(e);
                Err(HttpError::Protocol)
            }
        }
    }
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// One line about a freshly built module: what `build` prints on success.
pub fn summary(wasm: &[u8], limits: &apprt::Limits) -> Result<String, String> {
    let info = apprt::inspect(wasm).map_err(|e| apprt::LoadError::Parse(e).to_string())?;
    apprt::check_limits(&info, limits).map_err(|e| e.to_string())?;
    if !info.has_entry {
        return Err(apprt::LoadError::NoEntry.to_string());
    }
    let imports = info
        .imports
        .iter()
        .filter(|i| i.kind == apprt::wasm::ImportKind::Func)
        .count();
    let name = match info.manifest.name() {
        "" => "(unnamed)",
        n => n,
    };
    let memory = info.memory.map_or(0, |m| m.initial_bytes);
    let mut line = format!(
        "ok: {name}, {} bytes, memory {} KiB, {imports} imports, about {} KB RAM when loaded",
        wasm.len(),
        memory.div_ceil(1024),
        (apprt::estimate_heap_bytes(&info) as u64
            + info
                .memory
                .map_or(0, |m| if m.imported { m.initial_bytes } else { 0 }))
        .div_ceil(1024),
    );
    if info.manifest.fullscreen() {
        line.push_str(", fullscreen");
    }
    Ok(line)
}

async fn say(log: &mut dyn ByteSink, text: &str) {
    let _ = log.write_all(text.as_bytes()).await;
    if !text.ends_with('\n') {
        let _ = log.write_all(b"\n").await;
    }
}

impl<P: Platform> Service<P> {
    /// The build server URL in effect; empty if there is none.
    pub async fn build_url(&self) -> String {
        let mut buf = [0u8; 200];
        let saved = self
            .settings
            .lock()
            .await
            .get(KEY_BUILD_URL, &mut buf)
            .await;
        let url = saved
            .and_then(|n| core::str::from_utf8(buf.get(..n)?).ok())
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .unwrap_or(&self.cfg.build_url);
        String::from(url.trim_end_matches('/'))
    }

    pub(crate) async fn build_impl(
        &self,
        name: &str,
        lang: SourceLang,
        src: &mut dyn ByteSource,
        wasm: &mut dyn ByteSink,
        log: &mut dyn ByteSink,
    ) -> EnvResult<bool> {
        let policy = &self.cfg.policy;
        let base = self.build_url().await;
        if base.is_empty() {
            // (no network attempt; the shell prints it after "build: " with status 1)
            return Err(EnvError(format!(
                "apps are compiled on your own computer, not on the station: get the SDK from {}",
                crate::config::SDK_URL
            )));
        }
        let url = format!(
            "{base}/build?lang={}&name={}&format=wasm",
            match lang {
                SourceLang::Rust => "rust",
                SourceLang::C => "c",
            },
            percent_encode(name)
        );
        let deadline = Instant::now() + Duration::from_millis(policy.build_timeout_ms as u64);
        let left = || deadline.saturating_duration_since(Instant::now());
        let unreachable = |why: &dyn core::fmt::Display| {
            EnvError(format!("cannot use the build server at {base}: {why}"))
        };
        let mut body = SourceBody {
            src,
            sent: 0,
            max: policy.build_max_source,
            too_big: false,
            failed: None,
        };
        let head = HttpRequest {
            method: "POST",
            url: &url,
            headers: "Content-Type: text/plain; charset=utf-8\nAccept: application/wasm",
            body_len: None,
        };
        let mut resp = match with_timeout(left(), self.http.request(&head, &mut body)).await {
            Err(_) => return Err(unreachable(&"no answer in time")),
            Ok(Err(_)) if body.too_big => {
                return Err(EnvError(format!(
                    "source file larger than {} bytes",
                    policy.build_max_source
                )))
            }
            Ok(Err(_)) if body.failed.is_some() => {
                let e = body.failed.map_or(String::new(), |e| e.to_string());
                return Err(EnvError(format!("cannot read the source: {e}")));
            }
            Ok(Err(e)) => return Err(unreachable(&e)),
            Ok(Ok(resp)) => resp,
        };
        let status = resp.status();
        let mut chunk = [0u8; 1024];
        if status != 200 {
            // Diagnostics (422) or a server-side problem: plain text either way.
            let mut text: Vec<u8> = Vec::new();
            let mut truncated = false;
            loop {
                let n = match with_timeout(left(), resp.read(&mut chunk)).await {
                    Ok(Ok(n)) => n.min(chunk.len()),
                    _ => 0,
                };
                if n == 0 {
                    break;
                }
                let room = policy.build_max_diagnostics.saturating_sub(text.len());
                text.extend_from_slice(&chunk[..n.min(room)]);
                if n > room {
                    truncated = true;
                    break;
                }
            }
            if status != 422 {
                say(log, &format!("build server: HTTP {status}")).await;
            }
            let trimmed = text.trim_ascii_end();
            if !trimmed.is_empty() {
                let _ = log.write_all(trimmed).await;
                let _ = log.write_all(b"\n").await;
            }
            if truncated {
                say(log, "[more diagnostics were cut off]").await;
            }
            return Ok(false);
        }
        let limit = self.cfg.limits.max_module_bytes;
        let mut module: Vec<u8> = Vec::new();
        loop {
            let n = match with_timeout(left(), resp.read(&mut chunk)).await {
                Err(_) => return Err(unreachable(&"the answer stalled")),
                Ok(Err(e)) => return Err(unreachable(&e)),
                Ok(Ok(n)) => n.min(chunk.len()),
            };
            if n == 0 {
                break;
            }
            if module.len() + n > limit {
                say(
                    log,
                    &format!("the built module is larger than the device accepts ({limit} bytes)"),
                )
                .await;
                return Ok(false);
            }
            if module.try_reserve(n).is_err() {
                return Err(EnvError::new("out of memory receiving the module"));
            }
            module.extend_from_slice(&chunk[..n]);
            wasm.write_all(&chunk[..n])
                .await
                .map_err(|e| EnvError(format!("cannot write the module: {e}")))?;
        }
        if let Some(n) = resp
            .header("X-M5-Warnings")
            .and_then(|v| v.parse::<u32>().ok())
        {
            if n > 0 {
                say(log, &format!("{n} compiler warning(s)")).await;
            }
        }
        match summary(&module, &self.cfg.limits) {
            Ok(line) => {
                say(log, &line).await;
                // A new build may be the home app's second chance.
                self.watch.notify();
                Ok(true)
            }
            Err(why) => {
                say(
                    log,
                    &format!("the build server returned a module this device cannot run: {why}"),
                )
                .await;
                Ok(false)
            }
        }
    }
}
