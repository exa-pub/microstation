//! `grokctl probe ws`: a handshake check for the voice subsystem with the WebSocket handshake
//! of `crates/grokvoice`. A WebSocket upgrade request to the realtime endpoint **without a
//! secret**: it shows whether a non-browser client reaches the endpoint and how a refusal looks.
//! A complete upgrade needs a minted call secret, which is not a read-only step. No audio is
//! sent, no dictation and no call is started.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use embassy_time::{with_timeout, Duration, Instant};
use embedded_io_adapters::tokio_1::FromTokio;
use embedded_io_async::{ErrorType, Read, Write};
use grokvoice::net::RxBuf;
use grokvoice::ws::{handshake, HandshakeError, Upgrade};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

use crate::store::OsRng;

/// A TLS stream that keeps a copy of what the server sent.
struct Tapped {
    inner: FromTokio<TlsStream<TcpStream>>,
    seen: Rc<RefCell<Vec<u8>>>,
}

impl ErrorType for Tapped {
    type Error = std::io::Error;
}

impl Read for Tapped {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let n = self.inner.read(buf).await?;
        self.seen.borrow_mut().extend_from_slice(&buf[..n]);
        Ok(n)
    }
}

impl Write for Tapped {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        self.inner.write(buf).await
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner.flush().await
    }
}

async fn dial(host: &str, alpn: &[&str]) -> Result<(Tapped, Rc<RefCell<Vec<u8>>>), String> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.as_bytes().to_vec()).collect();
    let tcp = TcpStream::connect((host, 443))
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let _ = tcp.set_nodelay(true);
    let name =
        rustls::pki_types::ServerName::try_from(host.to_owned()).map_err(|e| e.to_string())?;
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .map_err(|e| format!("TLS: {e}"))?;
    {
        let (_, session) = tls.get_ref();
        println!(
            "{host}: {:?}, {:?}, ALPN offered {alpn:?}, selected {:?}",
            session.protocol_version(),
            session.negotiated_cipher_suite().map(|s| s.suite()),
            session
                .alpn_protocol()
                .map(|p| String::from_utf8_lossy(p).into_owned()),
        );
    }
    let seen = Rc::new(RefCell::new(Vec::new()));
    Ok((
        Tapped {
            inner: FromTokio::new(tls),
            seen: seen.clone(),
        },
        seen,
    ))
}

struct Random;

impl grokvoice::net::Rng for Random {
    fn fill(&mut self, buf: &mut [u8]) {
        grokclient::session::Rng::fill(&OsRng, buf);
    }
}

pub async fn ws(url: &str, origin_header: Option<&str>, alpn_http11: bool) -> Result<(), String> {
    let parsed = grokvoice::Url::parse(url).ok_or("not a wss URL")?;
    if !parsed.tls {
        return Err("the WebSocket probe needs a wss URL".into());
    }
    let alpn: &[&str] = if alpn_http11 { &["http/1.1"] } else { &[] };
    let (mut stream, seen) = dial(parsed.host, alpn).await?;
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(origin) = origin_header {
        headers.push(("Origin", origin));
    }
    let request = Upgrade {
        authority: parsed.authority,
        path: parsed.path,
        query: &[],
        // No secret: the point is to see the endpoint's answer to a non-browser upgrade.
        subprotocols: &[],
        headers: &headers,
    };
    let mut tx = vec![0u8; 2048];
    let mut rx_storage = vec![0u8; 4096];
    let mut rx = RxBuf::new(&mut rx_storage);
    let started = Instant::now();
    let result = with_timeout(
        Duration::from_secs(15),
        handshake(&mut stream, &mut Random, &request, &mut tx, &mut rx),
    )
    .await;
    let ms = started.elapsed().as_millis();
    match result {
        Err(_) => println!("upgrade: no answer within 15 s"),
        Ok(Ok(up)) => println!(
            "upgrade: 101 Switching Protocols after {ms} ms (subprotocol selected: {:?}); closing at once",
            up.subprotocol
        ),
        Ok(Err(HandshakeError::Status { status, body })) => println!(
            "upgrade refused after {ms} ms: HTTP {status}; body starts with {:?}",
            body.as_str()
        ),
        Ok(Err(e)) => println!("upgrade failed after {ms} ms: {e}"),
    }
    // The response head, names only (plus a few values that are protocol facts).
    let seen = seen.borrow();
    let head_end = seen
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(seen.len());
    for line in String::from_utf8_lossy(&seen[..head_end]).split("\r\n") {
        match line.split_once(':') {
            None => println!("  {line}"),
            Some((name, value)) => {
                let lower = name.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "content-type"
                        | "content-length"
                        | "server"
                        | "date"
                        | "upgrade"
                        | "connection"
                        | "www-authenticate"
                        | "cf-cache-status"
                        | "sec-websocket-version"
                        | "vary"
                ) {
                    println!("  {name}:{value}");
                } else {
                    println!("  {name}: <{} bytes>", value.trim().len());
                }
            }
        }
    }
    Ok(())
}
