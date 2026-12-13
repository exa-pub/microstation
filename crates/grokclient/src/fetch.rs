//! A bounded HTTP GET to an arbitrary host: avatar images, presigned blobs.
//!
//! The body is handed to a [`FetchSink`] piece by piece and never buffered. Redirects are
//! followed (at most three, never from https to http). The user's bearer token is sent **only
//! to the backend's own origin**; any other host gets a bare request, also after a redirect.

use alloc::string::String;

use embassy_time::Duration;

use crate::error::{Error, ProtocolError, Result};
use crate::http::{
    split_url, ConnConfig, ConnRole, Connector, HeadWriter, HttpConn, Method, NoBody, Origin,
    Request,
};
use crate::session::{Session, TokenStore};

/// Limits of one fetch.
#[derive(Debug, Clone, Copy)]
pub struct FetchOpts<'a> {
    /// Largest body accepted; a longer one fails with [`Error::TooLarge`] (before reading, if
    /// the server announces the length).
    pub max_bytes: u64,
    /// Redirects followed (capped at 3).
    pub max_redirects: u8,
    /// Deadline for the whole fetch.
    pub timeout: Duration,
    /// `Accept` header.
    pub accept: &'a str,
    /// Buffers of the transient connection. The transmit buffer is enlarged for the fetch if
    /// the URL needs it (the request head has to fit; presigned URLs are long).
    pub conn: ConnConfig,
}

impl Default for FetchOpts<'_> {
    fn default() -> Self {
        Self {
            max_bytes: 256 * 1024,
            max_redirects: 3,
            timeout: Duration::from_secs(30),
            accept: "*/*",
            conn: ConnConfig {
                rx_buf: 2048,
                tx_buf: 2048,
                ..ConnConfig::default()
            },
        }
    }
}

/// What the final response said before its body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchInfo {
    pub status: u16,
    pub content_type: Option<String>,
    pub content_length: Option<u64>,
    /// Bytes delivered to the sink.
    pub received: u64,
    /// Redirects followed.
    pub redirects: u8,
}

/// Receives a fetched body.
pub trait FetchSink {
    /// The response head of a 2xx answer; return `false` to stop without reading the body.
    fn begin(&mut self, _content_type: Option<&str>, _content_length: Option<u64>) -> bool {
        true
    }
    /// The next piece of the body. An error aborts the fetch.
    async fn data(&mut self, chunk: &[u8]) -> Result<()>;
}

impl FetchSink for alloc::vec::Vec<u8> {
    async fn data(&mut self, chunk: &[u8]) -> Result<()> {
        self.extend_from_slice(chunk);
        Ok(())
    }
}

/// Resolves a `Location` header against the URL it came from.
fn resolve(origin: &Origin, path: &str, location: &str) -> Result<String> {
    let location = location.trim();
    if location.len() > 2048 {
        return Err(ProtocolError::BadHead.into());
    }
    let scheme = if origin.tls { "https:" } else { "http:" };
    Ok(
        if location.starts_with("http://")
            || location.starts_with("https://")
            || location.starts_with("HTTP")
        {
            location.into()
        } else if let Some(rest) = location.strip_prefix("//") {
            alloc::format!("{scheme}//{rest}")
        } else if location.starts_with('/') {
            alloc::format!("{}{location}", origin.base())
        } else {
            let dir = path.split(['?', '#']).next().unwrap_or("/");
            let dir = &dir[..dir.rfind('/').map_or(0, |i| i + 1)];
            alloc::format!(
                "{}{}{location}",
                origin.base(),
                if dir.is_empty() { "/" } else { dir }
            )
        },
    )
}

impl<C: Connector, T: TokenStore> Session<'_, C, T> {
    /// Fetches `url` into `sink`. Non-2xx answers are reported as [`Error::Http`].
    pub async fn http_get<S: FetchSink>(
        &self,
        url: &str,
        opts: &FetchOpts<'_>,
        sink: &mut S,
    ) -> Result<FetchInfo> {
        let deadline = embassy_time::Instant::now() + opts.timeout;
        let mut url = String::from(url);
        let mut redirects = 0u8;
        let first_tls = split_url(&url)?.0.tls;
        loop {
            let (origin, path) = split_url(&url)?;
            if first_tls && !origin.tls {
                return Err(Error::Config("redirect from https to http refused"));
            }
            let path = if path.is_empty() { "/" } else { path };
            // The token never leaves the backend's origin.
            let token = if origin == *self.origin() && self.is_signed_in() {
                Some(self.access_token().await?)
            } else {
                None
            };
            let headers = |h: &mut HeadWriter<'_>| {
                h.header("User-Agent", self.client_info().user_agent());
                h.header("Accept", opts.accept);
                if let Some(token) = &token {
                    h.header_fmt("Authorization", format_args!("Bearer {token}"));
                }
            };
            let request = Request {
                method: Method::Get,
                path,
                headers: &headers,
                capture: ["location", "content-type"],
            };
            // The request head must fit the transmit buffer, and the URL decides its size:
            // production's avatar URLs are presigned object-store URLs of about 1.9 kB.
            let head = path.len()
                + origin.authority.len()
                + self.client_info().user_agent().len()
                + opts.accept.len()
                + token.as_ref().map_or(0, |t| t.len() + 32)
                + 96;
            let mut conn = HttpConn::new(
                self.pool().connector(),
                origin.clone(),
                ConnRole::Fetch,
                ConnConfig {
                    tx_buf: opts.conn.tx_buf.max(head),
                    ..opts.conn
                },
            );
            conn.set_deadline(Some(deadline));
            let head = conn.request(&request, &mut NoBody).await?;
            if origin == *self.origin() {
                if let Some(date) = head.date {
                    self.time().observe_date(date);
                }
            }
            if matches!(head.status, 301 | 302 | 303 | 307 | 308) {
                let Some(location) = head.captured[0].as_deref() else {
                    return Err(ProtocolError::BadHead.into());
                };
                if redirects >= opts.max_redirects.min(3) {
                    return Err(Error::Config("too many redirects"));
                }
                redirects += 1;
                url = resolve(&origin, path, location)?;
                continue;
            }
            if !(200..300).contains(&head.status) {
                return Err(Error::Http(head.status));
            }
            if head.encoded {
                return Err(ProtocolError::UnsupportedEncoding.into());
            }
            if head.content_length.is_some_and(|n| n > opts.max_bytes) {
                return Err(Error::TooLarge);
            }
            let mut info = FetchInfo {
                status: head.status,
                content_type: head.captured[1].clone(),
                content_length: head.content_length,
                received: 0,
                redirects,
            };
            if !sink.begin(info.content_type.as_deref(), info.content_length) {
                return Ok(info);
            }
            loop {
                let piece = conn.fill().await?;
                let n = piece.len();
                if n == 0 {
                    return Ok(info);
                }
                if info.received + n as u64 > opts.max_bytes {
                    return Err(Error::TooLarge);
                }
                sink.data(piece).await?;
                info.received += n as u64;
                conn.consume(n);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{ClientConfig, StoredSession};
    use crate::testutil::{block_on, FixedClock, FixedStore, MockConnector, NoRng, Script};
    use alloc::string::ToString;
    use alloc::vec::Vec;

    fn session_with<'a>(
        connector: &'a MockConnector,
        store: &'a FixedStore,
    ) -> Session<'a, MockConnector, FixedStore> {
        let config = ClientConfig {
            api_base: "https://api.test".into(),
            ..ClientConfig::default()
        };
        Session::new(
            connector,
            &FixedClock,
            &NoRng,
            store,
            "00000000-0000-4000-8000-000000000000",
            config,
        )
        .unwrap()
    }

    /// Production's avatar URLs are presigned object-store URLs of about 1.9 kB: the request
    /// head is larger than the default transmit buffer and must still go out whole.
    #[test]
    fn a_presigned_url_longer_than_the_transmit_buffer_is_fetched() {
        let store = FixedStore(None);
        let script = Script::per_connection(&[&[
            b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 4\r\n\r\n\x89PNG",
        ]]);
        let connector = MockConnector::new(script, 9);
        let session = session_with(&connector, &store);
        let signature = "s".repeat(3000);
        let url = alloc::format!("https://store.test/p/bot/avatar.png?X-Amz-Signature={signature}");
        assert!(url.len() > FetchOpts::default().conn.tx_buf);
        block_on(async {
            let mut body = Vec::new();
            let opts = FetchOpts {
                accept: "image/png,image/jpeg;q=0.9,*/*;q=0.5",
                ..FetchOpts::default()
            };
            let info = session.http_get(&url, &opts, &mut body).await.unwrap();
            assert_eq!((info.status, body.as_slice()), (200, b"\x89PNG".as_slice()));
        });
        let sent = String::from_utf8_lossy(&connector.sent(0)).to_string();
        assert!(sent.starts_with("GET /p/bot/avatar.png?X-Amz-Signature=sss"));
        assert!(sent.contains(&alloc::format!(
            "{signature} HTTP/1.1\r\nHost: store.test\r\n"
        )));
        assert!(!sent.contains("Authorization"));
    }

    #[test]
    fn redirects_are_followed_without_leaking_the_token() {
        let store = FixedStore(Some(StoredSession {
            access_token: "s3cr3t-token".into(),
            refresh_token: "r".into(),
            ..Default::default()
        }));
        // api.test -> (relative) -> api.test -> cdn.test -> body.
        let script = Script::per_connection(&[
            &[b"HTTP/1.1 302 Found\r\nLocation: /avatars/v2.png\r\nContent-Length: 0\r\n\r\n"],
            &[b"HTTP/1.1 307 Temporary Redirect\r\nLocation: https://cdn.test:8443/a/b.png?sig=1\r\nContent-Length: 0\r\n\r\n"],
            &[b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n\x89PNG\r\n3\r\nabc\r\n0\r\n\r\n"],
        ]);
        let connector = MockConnector::new(script, 9);
        let session = session_with(&connector, &store);
        block_on(async {
            assert!(session.restore().await.unwrap());
            let mut body = Vec::new();
            let info = session
                .http_get(
                    "https://api.test/avatars/v1.png",
                    &FetchOpts::default(),
                    &mut body,
                )
                .await
                .unwrap();
            assert_eq!(body, b"\x89PNGabc");
            assert_eq!(
                (
                    info.status,
                    info.redirects,
                    info.received,
                    info.content_type.as_deref()
                ),
                (200, 2, 7, Some("image/png"))
            );
        });
        let sent = |i: usize| String::from_utf8_lossy(&connector.sent(i)).to_string();
        assert_eq!(
            (connector.host(0), connector.host(1), connector.host(2)),
            (
                "api.test:443".to_string(),
                "api.test:443".to_string(),
                "cdn.test:8443".to_string()
            )
        );
        assert!(
            sent(0).starts_with("GET /avatars/v1.png HTTP/1.1\r\nHost: api.test\r\n")
                && sent(0).contains("Authorization: Bearer s3cr3t-token")
        );
        assert!(
            sent(1).starts_with("GET /avatars/v2.png HTTP/1.1")
                && sent(1).contains("Authorization: Bearer")
        );
        assert!(sent(2).starts_with("GET /a/b.png?sig=1 HTTP/1.1\r\nHost: cdn.test:8443\r\n"));
        assert!(
            !sent(2).to_ascii_lowercase().contains("authorization") && !sent(2).contains("s3cr3t"),
            "the token stays at home"
        );
    }

    #[test]
    fn redirect_loops_downgrades_and_oversized_bodies_are_refused() {
        let store = FixedStore(None);
        let hop: &[u8] =
            b"HTTP/1.1 302 Found\r\nLocation: https://cdn.test/again\r\nContent-Length: 0\r\n\r\n";
        let connector = MockConnector::new(
            Script::per_connection(&[&[hop], &[hop], &[hop], &[hop], &[hop]]),
            50,
        );
        let session = session_with(&connector, &store);
        let got = block_on(session.http_get(
            "https://cdn.test/start",
            &FetchOpts::default(),
            &mut Vec::new(),
        ));
        assert_eq!(got.unwrap_err(), Error::Config("too many redirects"));
        assert_eq!(
            connector.sent(4),
            b"",
            "three redirects are followed, the fourth is not"
        );

        let down: &[u8] =
            b"HTTP/1.1 301 Moved\r\nLocation: http://cdn.test/plain\r\nContent-Length: 0\r\n\r\n";
        let connector = MockConnector::new(
            Script::per_connection(&[&[down], &[b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nx"]]),
            50,
        );
        let session = session_with(&connector, &store);
        let got = block_on(session.http_get(
            "https://cdn.test/start",
            &FetchOpts::default(),
            &mut Vec::new(),
        ));
        assert_eq!(
            got.unwrap_err(),
            Error::Config("redirect from https to http refused")
        );

        // A body longer than the cap, announced or not.
        for head in ["Content-Length: 5000", "Connection: close"] {
            let mut blob = alloc::format!("HTTP/1.1 200 OK\r\n{head}\r\n\r\n").into_bytes();
            blob.extend_from_slice(&[b'x'; 5000]);
            let connector = MockConnector::new(Script::new(&[&blob]), 300);
            let session = session_with(&connector, &store);
            let mut body = Vec::new();
            let got = block_on(session.http_get(
                "http://cdn.test/big",
                &FetchOpts {
                    max_bytes: 1000,
                    ..FetchOpts::default()
                },
                &mut body,
            ));
            assert_eq!(got.unwrap_err(), Error::TooLarge);
            assert!(body.len() <= 1000);
        }
    }

    #[test]
    fn locations() {
        let origin = Origin::parse("https://cdn.example.com").unwrap();
        assert_eq!(
            resolve(&origin, "/a/b.png?x=1", "https://other.example/x").unwrap(),
            "https://other.example/x"
        );
        assert_eq!(
            resolve(&origin, "/a/b.png", "//other.example/x").unwrap(),
            "https://other.example/x"
        );
        assert_eq!(
            resolve(&origin, "/a/b.png", "/root.png").unwrap(),
            "https://cdn.example.com/root.png"
        );
        assert_eq!(
            resolve(&origin, "/a/b.png?x=1", "c.png").unwrap(),
            "https://cdn.example.com/a/c.png"
        );
        assert_eq!(
            resolve(&origin, "", "c.png").unwrap(),
            "https://cdn.example.com/c.png"
        );
    }
}
