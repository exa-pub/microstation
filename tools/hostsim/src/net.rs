//! The real-network connector of the host simulator: std sockets, and rustls for TLS, each
//! connection served by an I/O thread (`stationsim::PumpConn`) behind `station::platform::Net`.
//!
//! Reads are cancel-safe and never block the simulation thread, which is what the protocol
//! clients need: they drop a read to send something and come back to it later.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use station::platform::{Endpoint, Net, NetError, Security};
use stationsim::{offload, tcp_connect, PumpConn};

/// A TLS handshake that takes longer than this failed.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// Real TCP and TLS. Trusts the Mozilla roots plus any certificates added with [`HostNet::trust`].
/// Cheap to clone: one trust store serves every restart of the station.
#[derive(Clone)]
pub struct HostNet {
    roots: Arc<RootCertStore>,
}

impl HostNet {
    pub fn new() -> Self {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Self {
            roots: Arc::new(roots),
        }
    }

    /// Trust the certificates of a PEM file as well (a test CA). Returns how many were added.
    pub fn trust(&mut self, pem_path: &std::path::Path) -> std::io::Result<usize> {
        let mut rd = std::io::BufReader::new(std::fs::File::open(pem_path)?);
        let certs: Vec<CertificateDer<'static>> =
            rustls_pemfile::certs(&mut rd).collect::<Result<_, _>>()?;
        let (added, _) = Arc::make_mut(&mut self.roots).add_parsable_certificates(certs);
        if added == 0 {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "no usable certificate in the file",
            ));
        }
        Ok(added)
    }
}

/// An established TLS session as the blocking stream `PumpConn` wants: reads time out after a
/// few milliseconds (the socket's read timeout) and come back as `WouldBlock`.
struct TlsStream(StreamOwned<ClientConnection, TcpStream>);

impl Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for TlsStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl Drop for TlsStream {
    /// The I/O thread drops the stream when the station closed or dropped the connection: say
    /// goodbye properly (close_notify, FIN).
    fn drop(&mut self) {
        self.0.conn.send_close_notify();
        let _ = self.0.conn.complete_io(&mut self.0.sock);
        let _ = self.0.sock.shutdown(std::net::Shutdown::Both);
    }
}

/// Why a connection attempt failed: in the station's terms, and in words for the log.
type Failure = (NetError, String);

/// Why a handshake failed.
fn handshake_error(e: &std::io::Error) -> Failure {
    let tls = e
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>());
    let kind = match tls {
        Some(rustls::Error::InvalidCertificate(_)) => NetError::Certificate,
        Some(_) => NetError::Tls,
        None if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
            NetError::Timeout
        }
        None => NetError::Tls,
    };
    (kind, e.to_string())
}

/// Run the TLS handshake on a socket whose reads time out quickly. Done before the I/O thread
/// takes over, so that a certificate the station must not trust is an error of `connect`.
fn handshake(
    cfg: Arc<ClientConfig>,
    host: &str,
    mut sock: TcpStream,
) -> Result<TlsStream, Failure> {
    let name = ServerName::try_from(host.to_string())
        .map_err(|e| (NetError::Tls, format!("bad server name: {e}")))?;
    let mut conn = ClientConnection::new(cfg, name).map_err(|e| (NetError::Tls, e.to_string()))?;
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    while conn.is_handshaking() {
        match conn.complete_io(&mut sock) {
            Ok(_) => {}
            // the socket's short read timeout: the server has not answered yet
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) && Instant::now() < deadline => {}
            Err(e) => return Err(handshake_error(&e)),
        }
    }
    Ok(TlsStream(StreamOwned::new(conn, sock)))
}

/// A stream that is ready for its I/O thread.
enum Ready {
    Plain(TcpStream),
    Tls(Box<TlsStream>),
}

impl Net for HostNet {
    type Conn = PumpConn;

    async fn connect(&self, to: &Endpoint<'_>) -> Result<PumpConn, NetError> {
        let host = to.host.to_string();
        let port = to.port;
        let tls = match to.security {
            Security::Plain => None,
            Security::Tls { alpn } => {
                let mut cfg = ClientConfig::builder()
                    .with_root_certificates(self.roots.clone())
                    .with_no_client_auth();
                cfg.alpn_protocols = alpn.iter().map(|p| p.as_bytes().to_vec()).collect();
                Some(Arc::new(cfg))
            }
        };
        let target = format!("{host}:{port}");
        // the blocking part (connect, handshake) on a helper thread; the connection itself is
        // made here: it belongs to the simulation's thread
        let done = offload(move || {
            // `tcp_connect` sets the short read timeout `PumpConn` relies on
            let sock = tcp_connect(&host, port).map_err(|e| (e, String::new()))?;
            Ok(match tls {
                None => Ready::Plain(sock),
                Some(cfg) => Ready::Tls(Box::new(handshake(cfg, &host, sock)?)),
            })
        })
        .await
        .map(|ready| match ready {
            Ready::Plain(sock) => PumpConn::spawn(sock),
            Ready::Tls(session) => PumpConn::spawn(*session),
        });
        // logged here, on the simulation's thread: with its time, and where `wait-log` sees it
        done.map_err(|(kind, why): Failure| {
            if !why.is_empty() {
                log::warn!("hostsim: tls {target}: {why}");
            }
            kind
        })
    }
}
