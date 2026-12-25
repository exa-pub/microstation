//! The updater's HTTP client: a pull-style GET over [`Net`] with `Range`, redirects and a read
//! time-out, for `http://` and `https://`.
//!
//! Redirects are what a GitHub release download is made of: `releases/latest/download/NAME`
//! answers 302 to `releases/download/TAG/NAME`, which answers 302 to a signed URL of about
//! 1 KB on `release-assets.githubusercontent.com`. Each hop is a new connection, and over TLS
//! each host's certificate is checked against the roots (`Net::connect`, the host name as the
//! server name). A redirect never leads from `https://` to `http://`. The redirect target is
//! not kept: a resumed download asks the first URL again and gets a fresh signature.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use embassy_time::{with_timeout, Duration};
use embedded_io_async::{Read as _, Write as _};
use fwupdate::Response;

use crate::platform::{Connection, Endpoint, Net, NetError, Security};

/// Redirects followed after the first request (GitHub's downloads take two).
pub(crate) const MAX_REDIRECTS: usize = 5;
/// The longest URL a redirect may lead to (GitHub's signed URLs: about 1 KB).
pub(crate) const MAX_URL: usize = 4096;
/// The longest response head (a redirect from github.com: about 5.7 KB of headers).
const MAX_HEAD: usize = 16 * 1024;

/// GET over [`Net`] for the updater: one connection per request, closed with the body.
pub(crate) struct UpdateHttp<'n, N: Net> {
    pub net: &'n N,
    /// Told before every request (the radio is woken for it: `Hub::net_wanted`).
    pub wanted: &'n dyn Fn(),
    /// No byte for this long: the connection is given up.
    pub timeout: Duration,
}

/// The body of a response: exactly `Content-Length` bytes (or the chunks, or everything
/// until the peer closes), then 0.
pub(crate) struct Body<C: Connection> {
    conn: C,
    /// What was read together with the head.
    spare: Vec<u8>,
    pos: usize,
    /// Body bytes (of the current chunk) still to come; `None`: until the connection ends.
    left: Option<u64>,
    chunked: bool,
    done: bool,
    timeout: Duration,
}

impl<C: Connection> Body<C> {
    async fn raw(&mut self, out: &mut [u8]) -> Result<usize, NetError> {
        if self.pos < self.spare.len() {
            let n = out.len().min(self.spare.len() - self.pos);
            out[..n].copy_from_slice(&self.spare[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        match with_timeout(self.timeout, self.conn.read(out)).await {
            Ok(r) => r,
            Err(_) => Err(NetError::Timeout),
        }
    }

    /// The size line of the next chunk (0: the last one).
    async fn chunk_size(&mut self) -> Result<u64, NetError> {
        let (mut n, mut digits, mut ext) = (0u64, false, false);
        loop {
            let mut b = [0u8; 1];
            if self.raw(&mut b).await? == 0 {
                return Err(NetError::Closed);
            }
            match b[0] {
                b'\n' if digits => return Ok(n),
                // (the line end of the chunk before, and this line's CR)
                b'\r' | b'\n' => {}
                c if !ext => match (c as char).to_digit(16) {
                    Some(d) => {
                        n = n.saturating_mul(16) + d as u64;
                        digits = true;
                    }
                    None => ext = true,
                },
                _ => {}
            }
        }
    }
}

impl<C: Connection> embedded_io_async::ErrorType for Body<C> {
    type Error = NetError;
}

impl<C: Connection> embedded_io_async::Read for Body<C> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        if self.chunked && self.left == Some(0) && !self.done {
            match self.chunk_size().await? {
                0 => self.done = true,
                n => self.left = Some(n),
            }
        }
        let want = match self.left {
            Some(left) => buf.len().min(left.min(u32::MAX as u64) as usize),
            None => buf.len(),
        };
        if self.done || want == 0 {
            return Ok(0);
        }
        let n = self.raw(&mut buf[..want]).await?;
        match (n, self.left) {
            // ended before the announced length: the download is resumed later
            (0, Some(_)) => Err(NetError::Closed),
            (0, None) => {
                self.done = true;
                Ok(0)
            }
            (n, left) => {
                self.left = left.map(|l| l - n as u64);
                Ok(n)
            }
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The host of `url`, for the log (a signed URL's query is not written out).
fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', '?', '#']).next().unwrap_or("")
}

/// Where a redirect from `from` with `Location: location` leads, if the station goes there:
/// printable ASCII of at most [`MAX_URL`] bytes, and not from `https://` to `http://`.
pub(crate) fn redirect_target(from: &str, location: &str) -> Option<String> {
    let parts = fwupdate::manifest::join(from, location)?;
    let len: usize = parts.iter().map(|p| p.len()).sum();
    if len > MAX_URL {
        return None;
    }
    let mut next = String::with_capacity(len);
    parts.iter().for_each(|p| next.push_str(p));
    if !next.bytes().all(|b| (0x21..0x7F).contains(&b)) {
        return None;
    }
    if from.starts_with("https://") && !next.starts_with("https://") {
        return None;
    }
    Some(next)
}

impl<N: Net> fwupdate::HttpClient for UpdateHttp<'_, N> {
    type Error = NetError;
    type Body<'a>
        = Body<N::Conn>
    where
        Self: 'a;

    async fn get(&mut self, url: &str, from: u64) -> Result<Response<Body<N::Conn>>, NetError> {
        let limit = self.timeout;
        let mut url = String::from(url);
        (self.wanted)();
        for _hop in 0..=MAX_REDIRECTS {
            let (tls, host, port, path) = crate::url::split_url(&url).map_err(|_| NetError::Dns)?;
            let security = if tls {
                Security::Tls { alpn: &[] }
            } else {
                Security::Plain
            };
            let to = Endpoint {
                host,
                port,
                security,
            };
            let mut conn = with_timeout(limit, self.net.connect(&to))
                .await
                .map_err(|_| NetError::Timeout)??;
            let mut head = format!("GET {path} HTTP/1.1\r\nHost: {host}");
            if port != if tls { 443 } else { 80 } {
                let _ = write!(head, ":{port}");
            }
            head.push_str(
                "\r\nConnection: close\r\nAccept-Encoding: identity\r\nUser-Agent: station\r\n",
            );
            // (on every hop: a redirect carries no body, the last host serves the range)
            if from > 0 {
                let _ = write!(head, "Range: bytes={from}-\r\n");
            }
            head.push_str("\r\n");
            with_timeout(limit, async {
                conn.write_all(head.as_bytes()).await?;
                conn.flush().await
            })
            .await
            .map_err(|_| NetError::Timeout)??;
            drop(head);

            // ---- status line and headers
            let mut buf: Vec<u8> = Vec::with_capacity(1024);
            let end = loop {
                if let Some(i) = find(&buf, b"\r\n\r\n") {
                    break i + 4;
                }
                if buf.len() > MAX_HEAD {
                    return Err(NetError::Closed);
                }
                let mut chunk = [0u8; 256];
                let n = with_timeout(limit, conn.read(&mut chunk))
                    .await
                    .map_err(|_| NetError::Timeout)??;
                if n == 0 {
                    return Err(NetError::Closed);
                }
                buf.extend_from_slice(&chunk[..n]);
            };
            let text = String::from_utf8_lossy(&buf[..end]);
            let mut lines = text.split("\r\n");
            let status: u16 = lines
                .next()
                .and_then(|l| l.split_ascii_whitespace().nth(1))
                .and_then(|s| s.parse().ok())
                .ok_or(NetError::Closed)?;
            let (mut length, mut offset, mut location, mut chunked) = (None, 0u64, None, false);
            for line in lines {
                let Some((name, value)) = line.split_once(':') else {
                    continue;
                };
                let value = value.trim();
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.parse::<u64>().ok();
                } else if name.eq_ignore_ascii_case("content-range") {
                    // "bytes 4096-9999/10000"
                    offset = value
                        .trim_start_matches("bytes")
                        .trim()
                        .split('-')
                        .next()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                } else if name.eq_ignore_ascii_case("location") {
                    location = Some(value);
                } else if name.eq_ignore_ascii_case("transfer-encoding") {
                    chunked = value.to_ascii_lowercase().contains("chunked");
                }
            }
            if let (301 | 302 | 303 | 307 | 308, Some(loc)) = (status, location) {
                let Some(next) = redirect_target(&url, loc) else {
                    log::warn!(
                        "update: {} redirects to {} ({} bytes): not followed",
                        host_of(&url),
                        host_of(loc),
                        loc.len()
                    );
                    return Err(NetError::Closed);
                };
                drop(text);
                conn.close().await;
                url = next;
                continue;
            }
            drop(text);
            return Ok(Response {
                status,
                offset: if status == 206 { offset } else { 0 },
                body: Body {
                    conn,
                    spare: buf,
                    pos: end,
                    left: if chunked { Some(0) } else { length },
                    chunked,
                    done: false,
                    timeout: limit,
                },
            });
        }
        log::warn!("update: more than {MAX_REDIRECTS} redirects");
        Err(NetError::Closed)
    }
}

#[cfg(test)]
mod tests {
    //! Redirects against an in-memory web: hosts, statuses and headers as GitHub's release
    //! downloads have them (github.com twice, then a signed URL on the asset host).
    use super::*;

    use alloc::rc::Rc;
    use alloc::string::ToString;
    use core::cell::RefCell;
    use std::collections::HashMap;

    use fwupdate::image::CHIP_ESP32;
    use fwupdate::sim::{bootloader, package, test_image_versioned, Power, SimFlash, SimStore};
    use fwupdate::{
        boot_check, BoardId, Config, Header, HttpClient as _, Identity, Layout, Level, NoPacing,
        Origin, PageBuf, Phase, Region, UpdateError, Updater, Version,
    };

    use stationsim::{run, TimeMode};

    const REPO: &str = "https://github.com/exa-pub/microstation/releases";
    const ASSETS: &str = "https://release-assets.githubusercontent.com";

    enum Reply {
        Redirect(u16, String),
        File(Vec<u8>),
        /// A release asset: a redirect to a new signed URL on the asset host per request.
        Asset(Rc<Vec<u8>>),
        Signed(Rc<Vec<u8>>),
    }

    #[derive(Default)]
    struct World {
        replies: HashMap<String, Reply>,
        /// (TLS, host, port) of every connection.
        connects: Vec<(bool, String, u16)>,
        /// (URL, `Range` start) of every request.
        requests: Vec<(String, u64)>,
        /// Header bytes added to every redirect (github.com sends about 5.7 KB).
        padding: usize,
        /// A file's connection ends after this many body bytes.
        break_after: Option<usize>,
        signed: usize,
        /// TLS connections carry TLS 1.3 records, read by `tlsrec`'s reader (as the station's
        /// own record layer does); a reply whose URL contains this text gets one bit of its
        /// last record's last data byte flipped on the way.
        records: Option<&'static str>,
    }

    #[derive(Clone, Default)]
    struct Web(Rc<RefCell<World>>);

    impl Web {
        fn redirect(&self, from: &str, to: &str) {
            let r = Reply::Redirect(302, to.to_string());
            self.0.borrow_mut().replies.insert(from.to_string(), r);
        }
        fn file(&self, url: &str, data: &[u8]) {
            let r = Reply::File(data.to_vec());
            self.0.borrow_mut().replies.insert(url.to_string(), r);
        }
        /// `tag`'s asset `name`, and `latest/download/name` while `tag` is the latest release.
        fn release(&self, tag: &str, name: &str, data: &[u8]) {
            let url = format!("{REPO}/download/{tag}/{name}");
            let r = Reply::Asset(Rc::new(data.to_vec()));
            self.0.borrow_mut().replies.insert(url.clone(), r);
            self.redirect(&format!("{REPO}/latest/download/{name}"), &url);
        }
        /// Every signed URL handed out so far stops working.
        fn expire(&self) {
            self.0
                .borrow_mut()
                .replies
                .retain(|_, r| !matches!(r, Reply::Signed(_)));
        }
        fn connects(&self) -> Vec<(bool, String, u16)> {
            self.0.borrow().connects.clone()
        }
        fn requests(&self) -> Vec<(String, u64)> {
            self.0.borrow().requests.clone()
        }

        fn respond(&self, url: &str, from: u64) -> Vec<u8> {
            let mut w = self.0.borrow_mut();
            w.requests.push((url.to_string(), from));
            let pad = "p".repeat(w.padding);
            let redirect = |status: u16, loc: &str| {
                format!(
                    "HTTP/1.1 {status} Found\r\nLocation: {loc}\r\nContent-Length: 0\r\n\
                     Content-Security-Policy: {pad}\r\n\r\n"
                )
                .into_bytes()
            };
            let data = match w.replies.get(url) {
                None if url.starts_with(ASSETS) => {
                    return b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".to_vec()
                }
                None => return b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
                Some(Reply::Redirect(status, loc)) => return redirect(*status, loc),
                Some(Reply::Asset(data)) => {
                    let data = data.clone();
                    w.signed += 1;
                    let sig = format!("{:x}", w.signed).repeat(900);
                    let loc = format!(
                        "{ASSETS}/github-production-release-asset/1/{}?sp=r&se=2026-12-13T04%3A00%3A00Z&sig={sig}",
                        w.signed
                    );
                    w.replies.insert(loc.clone(), Reply::Signed(data));
                    return redirect(302, &loc);
                }
                Some(Reply::File(data)) => data.clone(),
                Some(Reply::Signed(data)) => data.to_vec(),
            };
            let from = (from as usize).min(data.len());
            let mut out = if from > 0 {
                format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{}\r\n",
                    data.len() - 1,
                    data.len()
                )
            } else {
                "HTTP/1.1 200 OK\r\n".to_string()
            };
            let _ = write!(out, "Content-Length: {}\r\n\r\n", data.len() - from);
            let mut out = out.into_bytes();
            let body = &data[from..];
            out.extend_from_slice(&body[..body.len().min(w.break_after.unwrap_or(usize::MAX))]);
            out
        }
    }

    struct FakeConn {
        web: Web,
        base: String,
        host: String,
        sent: Vec<u8>,
        reply: Option<Vec<u8>>,
        pos: usize,
        /// TLS records: the reader, and plaintext it handed up that is not read yet.
        tls: Option<(tlsrec::Reader, std::collections::VecDeque<u8>)>,
    }

    const SECRET: tlsrec::Secret = [0x5c; 32];

    /// `reply` as a server sends it: records of at most 16 kB (the first one short, the
    /// head), optionally with one bit of the last data byte's ciphertext flipped.
    fn sealed(reply: &[u8], tamper: bool) -> Vec<u8> {
        let mut w = tlsrec::Writer::new(&SECRET);
        let mut wire = Vec::new();
        let head = reply.len().min(300);
        for piece in core::iter::once(&reply[..head]).chain(reply[head..].chunks(16_384)) {
            let mut rec = vec![0u8; piece.len() + tlsrec::OVERHEAD];
            let n = w.seal(23, piece, &mut rec);
            wire.extend_from_slice(&rec[..n]);
        }
        if tamper {
            // (before the tag and the content type)
            let at = wire.len() - 16 - 2;
            wire[at] ^= 0x10;
        }
        wire
    }

    impl FakeConn {
        /// The next bytes of the reply, through the record reader for a TLS connection.
        fn take(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
            let reply = self.reply.as_mut().unwrap();
            let Some((r, plain)) = self.tls.as_mut() else {
                // (in pieces, as TCP hands them over)
                let n = buf.len().min(reply.len() - self.pos).min(1460);
                buf[..n].copy_from_slice(&reply[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            };
            while plain.is_empty() {
                if self.pos == reply.len() {
                    // (a clean end only between records)
                    return r.end().map(|()| 0).map_err(|_| NetError::Tls);
                }
                let n = (reply.len() - self.pos).min(1460);
                let seg = &mut reply[self.pos..self.pos + n];
                self.pos += n;
                let mut i = 0;
                while i < seg.len() {
                    let (used, out) = r.step(&mut seg[i..]).map_err(|_| NetError::Tls)?;
                    match out {
                        tlsrec::Out::Data { pre, at, len } => {
                            plain.extend(pre.lead.into_iter().chain(pre.byte));
                            plain.extend(core::iter::repeat_n(0, pre.zeros));
                            plain.extend(&seg[i + at..i + at + len]);
                        }
                        tlsrec::Out::Small(len) => plain.extend(r.small(len).iter()),
                        _ => {}
                    }
                    i += used;
                }
            }
            let n = buf.len().min(plain.len());
            for (b, p) in buf[..n].iter_mut().zip(plain.drain(..n)) {
                *b = p;
            }
            Ok(n)
        }
    }

    impl embedded_io_async::ErrorType for FakeConn {
        type Error = NetError;
    }

    impl embedded_io_async::Write for FakeConn {
        async fn write(&mut self, data: &[u8]) -> Result<usize, NetError> {
            self.sent.extend_from_slice(data);
            Ok(data.len())
        }

        async fn flush(&mut self) -> Result<(), NetError> {
            Ok(())
        }
    }

    impl embedded_io_async::Read for FakeConn {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
            if self.reply.is_none() {
                let head = String::from_utf8(self.sent.clone()).unwrap();
                assert!(
                    head.ends_with("\r\n\r\n"),
                    "read before the request: {head}"
                );
                let path = head.split(' ').nth(1).unwrap();
                assert!(
                    head.contains(&format!("\r\nHost: {}\r\n", self.host)),
                    "{head}"
                );
                let from = head
                    .split("\r\n")
                    .find_map(|l| l.strip_prefix("Range: bytes="))
                    .map_or(0, |r| r.trim_end_matches('-').parse().unwrap());
                let url = format!("{}{path}", self.base);
                let reply = self.web.respond(&url, from);
                self.reply = Some(match self.tls {
                    Some(_) => {
                        let tamper = self.web.0.borrow().records;
                        sealed(&reply, tamper.is_some_and(|t| url.contains(t)))
                    }
                    None => reply,
                });
            }
            self.take(buf)
        }
    }

    impl grokvoice::RxOffload for FakeConn {}

    impl Connection for FakeConn {
        async fn close(&mut self) {}
    }

    impl Net for Web {
        type Conn = FakeConn;
        async fn connect(&self, to: &Endpoint<'_>) -> Result<FakeConn, NetError> {
            let tls = matches!(to.security, Security::Tls { .. });
            let (scheme, default) = if tls { ("https", 443) } else { ("http", 80) };
            let host = if to.port == default {
                to.host.to_string()
            } else {
                format!("{}:{}", to.host, to.port)
            };
            let mut w = self.0.borrow_mut();
            w.connects.push((tls, to.host.to_string(), to.port));
            let records = tls && w.records.is_some();
            drop(w);
            Ok(FakeConn {
                web: self.clone(),
                base: format!("{scheme}://{host}"),
                host,
                sent: Vec::new(),
                reply: None,
                pos: 0,
                tls: records.then(|| {
                    (
                        tlsrec::Reader::new(&SECRET),
                        std::collections::VecDeque::new(),
                    )
                }),
            })
        }
    }

    fn http(web: &Web) -> UpdateHttp<'_, Web> {
        UpdateHttp {
            net: web,
            wanted: &|| {},
            timeout: Duration::from_secs(5),
        }
    }

    /// GET `url` from `from`: status, offset and the whole body.
    fn get(web: &Web, url: &str, from: u64) -> Result<(u16, u64, Vec<u8>), NetError> {
        run(TimeMode::Virtual, async {
            let mut client = http(web);
            let mut resp = client.get(url, from).await?;
            let mut body = Vec::new();
            let mut buf = [0u8; 700];
            loop {
                let n = resp.body.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&buf[..n]);
            }
            Ok((resp.status, resp.offset, body))
        })
    }

    fn data(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    #[test]
    fn chains_of_one_to_three_redirects_are_followed() {
        for hops in 1..=3 {
            let web = Web::default();
            // absolute, host-relative and path-relative locations
            web.redirect("http://a.test/f0", "http://a.test/d/f1");
            web.redirect("http://a.test/d/f1", "/d/e/f2");
            web.redirect("http://a.test/d/e/f2", "f3");
            let file = data(10_000);
            let last = [
                "http://a.test/d/f1",
                "http://a.test/d/e/f2",
                "http://a.test/d/e/f3",
            ];
            web.file(last[hops - 1], &file);
            let got = get(&web, "http://a.test/f0", 0).unwrap();
            assert_eq!(got, (200, 0, file), "{hops} hops");
            assert_eq!(web.connects().len(), hops + 1);
        }
    }

    #[test]
    fn a_github_download_crosses_hosts_over_tls_with_each_host_checked() {
        let web = Web::default();
        web.0.borrow_mut().padding = 5_800;
        let file = data(3_000);
        web.release("v1.2.3", "core2-v13-1.2.3.gbfw", &file);
        let url = format!("{REPO}/latest/download/core2-v13-1.2.3.gbfw");
        assert_eq!(get(&web, &url, 0).unwrap(), (200, 0, file));
        // every hop a TLS connection to the host of its URL (the host is the server name
        // the certificate is checked against)
        let connects = web.connects();
        assert_eq!(
            connects,
            [
                (true, "github.com".to_string(), 443),
                (true, "github.com".to_string(), 443),
                (
                    true,
                    "release-assets.githubusercontent.com".to_string(),
                    443
                ),
            ]
        );
        let requests = web.requests();
        assert_eq!(
            requests[1].0,
            format!("{REPO}/download/v1.2.3/core2-v13-1.2.3.gbfw")
        );
        assert!(requests[2].0.len() > 900 && requests[2].0.starts_with(ASSETS));
    }

    #[test]
    fn a_redirect_from_https_to_http_is_refused() {
        let web = Web::default();
        web.redirect("https://a.test/f", "http://b.test/f");
        web.file("http://b.test/f", b"plain");
        assert_eq!(get(&web, "https://a.test/f", 0), Err(NetError::Closed));
        assert_eq!(web.connects().len(), 1, "nothing was asked over plain HTTP");
        // the other way is fine
        web.redirect("http://c.test/f", "https://d.test/f");
        web.file("https://d.test/f", b"secure");
        assert_eq!(get(&web, "http://c.test/f", 0).unwrap().2, b"secure");
    }

    #[test]
    fn at_most_five_redirects() {
        let web = Web::default();
        for i in 0..6 {
            web.redirect(&format!("https://a.test/{i}"), &format!("/{}", i + 1));
        }
        web.file("https://a.test/6", b"six");
        // five redirects: the sixth request gets the file
        assert_eq!(get(&web, "https://a.test/1", 0).unwrap().2, b"six");
        assert_eq!(web.connects().len(), MAX_REDIRECTS + 1);
        // six: refused after the sixth request
        assert_eq!(get(&web, "https://a.test/0", 0), Err(NetError::Closed));
        assert_eq!(web.connects().len(), 2 * (MAX_REDIRECTS + 1));
    }

    #[test]
    fn a_long_signed_url_is_followed_and_a_huge_one_refused() {
        let web = Web::default();
        let long = format!("{ASSETS}/asset?sig={}", "s".repeat(3_000));
        web.redirect("https://github.com/x", &long);
        web.file(&long, b"payload");
        assert_eq!(get(&web, "https://github.com/x", 0).unwrap().2, b"payload");
        assert_eq!(web.requests()[1].0, long);

        let huge = format!("{ASSETS}/asset?sig={}", "s".repeat(MAX_URL));
        web.redirect("https://github.com/y", &huge);
        web.file(&huge, b"payload");
        assert_eq!(get(&web, "https://github.com/y", 0), Err(NetError::Closed));
        // and a location with a space or a control character
        web.redirect("https://github.com/z", "/a b");
        assert_eq!(get(&web, "https://github.com/z", 0), Err(NetError::Closed));
    }

    #[test]
    fn a_range_is_asked_on_every_hop_and_served_by_the_last() {
        let web = Web::default();
        let file = data(20_000);
        web.release("v1.0.0", "p.gbfw", &file);
        let url = format!("{REPO}/latest/download/p.gbfw");
        let (status, offset, body) = get(&web, &url, 12_345).unwrap();
        assert_eq!((status, offset), (206, 12_345));
        assert_eq!(body, file[12_345..]);
        assert!(web.requests().iter().all(|r| r.1 == 12_345));
    }

    const LAYOUT: Layout = Layout {
        otadata: 0xF000,
        slots: [
            Region {
                offset: 0x20000,
                len: 0x10000,
            },
            Region {
                offset: 0x30000,
                len: 0x10000,
            },
        ],
    };

    /// The release `version`'s package and manifest on the fake GitHub, as the CI publishes
    /// them (firmware/release.sh: the manifest names the package by its versioned URL).
    fn publish(web: &Web, version: &str, seed: u64) -> Vec<u8> {
        let v = Version::parse(version).unwrap();
        let pkg = package(
            "core2-v13",
            v,
            Version::NONE,
            &test_image_versioned(CHIP_ESP32, seed, 40_000, version),
        );
        let sha: String = Header::parse(&pkg)
            .unwrap()
            .sha256
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let tag = format!("v{version}");
        let manifest = format!(
            r#"{{"format":1,"board":"core2-v13","releases":[{{"version":"{version}","url":"{REPO}/download/{tag}/core2-v13-{version}.gbfw","size":{},"sha256":"{sha}"}}]}}"#,
            pkg.len()
        );
        web.release(&tag, &format!("core2-v13-{version}.gbfw"), &pkg);
        web.release(&tag, "manifest-core2-v13.json", manifest.as_bytes());
        pkg
    }

    #[test]
    fn manifest_and_package_through_github_redirects_with_a_resume() {
        let web = Web::default();
        web.0.borrow_mut().padding = 5_800;
        publish(&web, "0.3.0", 3);
        let manifest_url = format!("{REPO}/latest/download/manifest-core2-v13.json");

        let power = Power::new();
        let mut flash = SimFlash::with_power(0x40000, power.clone());
        flash.load(
            LAYOUT.slots[0].offset,
            &test_image_versioned(CHIP_ESP32, 1, 40_000, "0.1.0"),
        );
        let boot = bootloader(&mut flash, &LAYOUT, CHIP_ESP32).unwrap();
        let report = boot_check(&mut flash, &LAYOUT, boot.slot).unwrap();
        let mut cfg = Config::new(Identity {
            image: BoardId::new("core2-v13").unwrap(),
            board: BoardId::new("core2-v13").unwrap(),
            chip_id: CHIP_ESP32,
            running: Version::new(0, 1, 0),
        });
        cfg.checkpoint = 8192;
        let staged = run(TimeMode::Virtual, async {
            let mut up = Updater::open(
                &mut flash,
                SimStore::new(power),
                LAYOUT,
                cfg,
                boot.slot,
                report,
            )
            .await;
            let mut client = http(&web);
            let mut buf = PageBuf::new();
            let offer = up
                .check(
                    &mut client,
                    &manifest_url,
                    Origin::Auto,
                    b"device",
                    &mut buf,
                )
                .await
                .unwrap()
                .expect("0.3.0 is offered");
            assert_eq!(
                offer.release.url.as_str(),
                format!("{REPO}/download/v0.3.0/core2-v13-0.3.0.gbfw")
            );
            // a newer release appears meanwhile: the offered one is still where it was
            publish(&web, "0.4.0", 4);
            // the first connection breaks off
            web.0.borrow_mut().break_after = Some(20_000);
            let err = up
                .download(
                    &mut client,
                    &offer.release,
                    Origin::Auto,
                    &mut buf,
                    &mut NoPacing,
                )
                .await;
            assert_eq!(err, Err(UpdateError::Transfer));
            assert_eq!(up.state().phase, Phase::Downloading);
            assert!(up.state().written >= 16_384, "{:?}", up.state());
            // later: the signature has expired; the resume asks github.com again
            web.0.borrow_mut().break_after = None;
            web.expire();
            up.download(
                &mut client,
                &offer.release,
                Origin::Auto,
                &mut buf,
                &mut NoPacing,
            )
            .await
            .unwrap();
            up.apply(Level::Backend, &mut buf, &mut NoPacing)
                .await
                .unwrap()
        });
        assert_eq!(staged, Version::new(0, 3, 0));
        let requests = web.requests();
        // (the first three: the manifest's)
        assert!(requests[0]
            .0
            .ends_with("/latest/download/manifest-core2-v13.json"));
        let package = &requests[3..];
        // the versioned URL (no `latest`), then its signed URL; twice
        assert_eq!(package.len(), 4, "{package:?}");
        let (first, resume) = (&package[..2], &package[2..]);
        assert!(first.iter().all(|r| r.1 == 0));
        assert_eq!(
            first[0].0,
            format!("{REPO}/download/v0.3.0/core2-v13-0.3.0.gbfw")
        );
        assert_eq!(resume[0].0, first[0].0);
        assert!(resume[0].1 > 0 && resume.iter().all(|r| r.1 == resume[0].1));
        assert_ne!(resume[1].0, first[1].0, "a new signed URL");
    }

    /// Over TLS records, a forged bit in the last bytes of the manifest or of the package
    /// fails the connection before either response looks complete: the manifest is never
    /// parsed, the image never hashed nor staged. The same release unforged goes through.
    #[test]
    fn a_tampered_manifest_or_package_never_completes() {
        let web = Web::default();
        web.0.borrow_mut().padding = 5_800;
        publish(&web, "0.3.0", 3);
        let manifest_url = format!("{REPO}/latest/download/manifest-core2-v13.json");
        let power = Power::new();
        let mut flash = SimFlash::with_power(0x40000, power.clone());
        flash.load(
            LAYOUT.slots[0].offset,
            &test_image_versioned(CHIP_ESP32, 1, 40_000, "0.1.0"),
        );
        let boot = bootloader(&mut flash, &LAYOUT, CHIP_ESP32).unwrap();
        let report = boot_check(&mut flash, &LAYOUT, boot.slot).unwrap();
        let cfg = Config::new(Identity {
            image: BoardId::new("core2-v13").unwrap(),
            board: BoardId::new("core2-v13").unwrap(),
            chip_id: CHIP_ESP32,
            running: Version::new(0, 1, 0),
        });
        let staged = run(TimeMode::Virtual, async {
            let mut up = Updater::open(
                &mut flash,
                SimStore::new(power),
                LAYOUT,
                cfg,
                boot.slot,
                report,
            )
            .await;
            let mut client = http(&web);
            let mut buf = PageBuf::new();
            // the manifest's last byte forged (on the asset host, after two redirects)
            web.0.borrow_mut().records = Some(ASSETS);
            let check = up
                .check(
                    &mut client,
                    &manifest_url,
                    Origin::Auto,
                    b"device",
                    &mut buf,
                )
                .await;
            assert_eq!(check.err(), Some(UpdateError::Transfer));
            web.0.borrow_mut().records = Some("never");
            let offer = up
                .check(
                    &mut client,
                    &manifest_url,
                    Origin::Auto,
                    b"device",
                    &mut buf,
                )
                .await
                .unwrap()
                .expect("0.3.0 is offered");
            // the package's last byte forged: a transfer error, not a hash mismatch (the
            // image was never complete), and nothing staged
            web.0.borrow_mut().records = Some(ASSETS);
            let err = up
                .download(
                    &mut client,
                    &offer.release,
                    Origin::Auto,
                    &mut buf,
                    &mut NoPacing,
                )
                .await;
            assert_eq!(err, Err(UpdateError::Transfer));
            assert_eq!(up.state().phase, Phase::Downloading);
            assert!(up.staged().is_none());
            web.0.borrow_mut().records = Some("never");
            up.download(
                &mut client,
                &offer.release,
                Origin::Auto,
                &mut buf,
                &mut NoPacing,
            )
            .await
            .unwrap();
            up.apply(Level::Backend, &mut buf, &mut NoPacing)
                .await
                .unwrap()
        });
        assert_eq!(staged, Version::new(0, 3, 0));
    }
}
