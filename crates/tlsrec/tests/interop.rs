//! Interop with a real TLS 1.3 stack: a rustls server (ChaCha20-Poly1305 only) on a local
//! socket. The handshake is done by a rustls client fed one record at a time, so that it reads
//! nothing beyond the server's Finished; from then on the socket belongs to this crate's
//! reader and writer, with the client's traffic secrets (rustls's key log) — as the station
//! takes a connection over from MbedTLS.
//!
//! The server sends NewSessionTickets, 300 kB of data in records of every size, a KeyUpdate
//! that asks for ours, more data; reads what we send (after our KeyUpdate, under the new key);
//! answers our own KeyUpdate request; closes with close_notify. Our records are checked by
//! rustls (tags and all); its records are read in pieces of random sizes.
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{ring as provider, CryptoProvider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tlsrec::{Out, Reader, Secret, Writer};

#[allow(deprecated)] // (the plain provider: no post-quantum key exchange is needed here)
fn chacha_only() -> Arc<CryptoProvider> {
    Arc::new(CryptoProvider {
        cipher_suites: vec![provider::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256],
        ..provider::default_provider()
    })
}

#[derive(Debug, Default)]
struct Keys(Mutex<HashMap<String, Vec<u8>>>);

impl rustls::KeyLog for Keys {
    fn log(&self, label: &str, _client_random: &[u8], secret: &[u8]) {
        self.0
            .lock()
            .unwrap()
            .insert(label.to_owned(), secret.to_vec());
    }
    fn will_log(&self, _label: &str) -> bool {
        true
    }
}

#[derive(Debug)]
struct AnyCert(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }
}

fn data(seed: u64, n: usize) -> Vec<u8> {
    let mut r = Lcg(seed);
    (0..n).map(|_| r.next() as u8).collect()
}

const A: usize = 300_000;
const B: usize = 50_000;

fn server(listener: TcpListener) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key = PrivateKeyDer::Pkcs8(cert.key_pair.serialize_der().into());
    let mut cfg = rustls::ServerConfig::builder_with_provider(chacha_only())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.der().clone()], key)
        .unwrap();
    cfg.send_tls13_tickets = 3;
    let (sock, _) = listener.accept().unwrap();
    let conn = rustls::ServerConnection::new(Arc::new(cfg)).unwrap();
    let mut tls = rustls::StreamOwned::new(conn, sock);
    // data in records of all sizes: many writes of random length
    let a = data(1, A);
    let mut r = Lcg(9);
    let mut at = 0;
    while at < A {
        let n = (1 + (r.next() % 20000) as usize).min(A - at);
        tls.write_all(&a[at..at + n]).unwrap();
        at += n;
    }
    tls.flush().unwrap();
    // a KeyUpdate that asks for ours, then more data under the new key
    tls.conn.refresh_traffic_keys().unwrap();
    tls.write_all(&data(2, B)).unwrap();
    tls.flush().unwrap();
    // what the client says (after its own KeyUpdate)
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    while !got.ends_with(b"\n") {
        let n = tls.read(&mut buf).unwrap();
        assert!(n > 0, "the client closed early");
        got.extend_from_slice(&buf[..n]);
    }
    let mut reply = b"heard: ".to_vec();
    reply.extend_from_slice(&got);
    // (the client asked for a KeyUpdate with its message: rustls answers it before this)
    tls.write_all(&reply).unwrap();
    tls.conn.send_close_notify();
    tls.flush().unwrap();
    while tls.conn.wants_write() {
        tls.conn.write_tls(&mut tls.sock).unwrap();
    }
}

/// Reads one whole TLS record from the socket.
fn record(sock: &mut TcpStream) -> Vec<u8> {
    let mut rec = vec![0u8; 5];
    sock.read_exact(&mut rec).unwrap();
    let len = u16::from_be_bytes([rec[3], rec[4]]) as usize;
    rec.resize(5 + len, 0);
    sock.read_exact(&mut rec[5..]).unwrap();
    rec
}

/// Reads from the socket in pieces of random size and hands them to the reader, until
/// `want` plaintext bytes have come (or the peer has closed: `true`).
fn read_plain(
    sock: &mut TcpStream,
    r: &mut Reader,
    rng: &mut Lcg,
    out: &mut Vec<u8>,
    want: usize,
) -> bool {
    let mut buf = vec![0u8; 4000];
    while out.len() < want {
        let n = 1 + (rng.next() % 3000) as usize;
        let n = sock.read(&mut buf[..n]).unwrap();
        if n == 0 {
            panic!("EOF before close_notify");
        }
        let seg = &mut buf[..n];
        let mut i = 0;
        while i < seg.len() {
            let (used, o) = r.step(&mut seg[i..]).expect("a record the reader takes");
            match o {
                Out::None => {}
                Out::Data { pre, at, len } => {
                    out.extend(pre.lead);
                    out.extend(pre.byte);
                    out.extend(std::iter::repeat_n(0, pre.zeros));
                    out.extend_from_slice(&seg[i + at..i + at + len]);
                }
                Out::Small(len) => out.extend_from_slice(r.small(len)),
                Out::Tickets(n) => {
                    // rustls's tickets: well-formed, a lifetime, a nonce
                    assert_eq!(r.tickets().count(), usize::from(n));
                    for t in r.tickets() {
                        assert!(t.lifetime > 0 && !t.ticket.is_empty(), "{t:?}");
                        TICKETS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                Out::Closed => return true,
            }
            i += used;
        }
    }
    false
}

/// Tickets handed up by the reader and parsed.
static TICKETS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[test]
fn against_rustls() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = std::thread::spawn(move || server(listener));

    let keys = Arc::new(Keys::default());
    let provider = chacha_only();
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCert(provider)))
        .with_no_client_auth();
    cfg.key_log = keys.clone();
    let mut conn =
        rustls::ClientConnection::new(Arc::new(cfg), ServerName::try_from("localhost").unwrap())
            .unwrap();
    let mut sock = TcpStream::connect(addr).unwrap();
    // the handshake, one record at a time
    loop {
        while conn.wants_write() {
            conn.write_tls(&mut sock).unwrap();
        }
        if !conn.is_handshaking() {
            break;
        }
        let rec = record(&mut sock);
        conn.read_tls(&mut &rec[..]).unwrap();
        conn.process_new_packets().unwrap();
    }
    let secret =
        |label: &str| -> Secret { keys.0.lock().unwrap()[label].as_slice().try_into().unwrap() };
    let mut r = Reader::new(&secret("SERVER_TRAFFIC_SECRET_0"));
    let mut w = Writer::new(&secret("CLIENT_TRAFFIC_SECRET_0"));
    drop(conn);

    let mut rng = Lcg(77);
    let mut got = Vec::new();
    assert!(!read_plain(&mut sock, &mut r, &mut rng, &mut got, A + B));
    assert_eq!(got.len(), A + B);
    assert!(got[..A] == data(1, A)[..], "the first part");
    assert!(
        got[A..] == data(2, B)[..],
        "the part after the server's KeyUpdate"
    );
    assert!(r.stats.tickets >= 1, "tickets: {}", r.stats.tickets);
    assert_eq!(
        TICKETS.load(std::sync::atomic::Ordering::Relaxed),
        r.stats.tickets,
        "every ticket handed up and parsed"
    );
    assert_eq!(r.stats.key_updates, 1);
    assert!(
        r.take_update_request(),
        "the server asked for our KeyUpdate"
    );

    // our KeyUpdate (asking for the server's too), then a line under the new key
    let mut out = vec![0u8; 256];
    let mut n = w.key_update(true, &mut out);
    n += w.seal(23, b"hello from tlsrec\n", &mut out[n..]);
    sock.write_all(&out[..n]).unwrap();

    let mut reply = Vec::new();
    let closed = read_plain(&mut sock, &mut r, &mut rng, &mut reply, usize::MAX);
    assert!(closed, "close_notify");
    assert_eq!(reply, b"heard: hello from tlsrec\n");
    assert_eq!(r.stats.key_updates, 2, "the server answered our request");
    assert!(!r.take_update_request());
    srv.join().unwrap();
    eprintln!(
        "records {}, short {}, tickets {}, key updates {}",
        r.stats.records, r.stats.small, r.stats.tickets, r.stats.key_updates
    );
}
