//! Outgoing connections: our own TCP (`netrun/src/tcp.rs`, `crates/nettcp`), optionally under MbedTLS
//! (`mbedtls-rs`), behind `station::platform::Net`.
//!
//! A connection's received bytes stay in the radio's frames until they are read (no receive
//! buffer; the window is a constant, `tcp::CONFIG`); what it sends waits in a 32 kB buffer
//! (PSRAM): one buffer-full per round trip. On the board, with 8 kB and the backend 110–180 ms
//! away, a dictation was uploaded at 45–58 kB/s — 5 s for 7 s of speech, the largest part of
//! the wait after the user stopped speaking.
//! The trust roots are read-only data in flash: every `certs/*.pem` of the firmware directory,
//! plus the file named by `STATION_TEST_CA` at build time (for `tools/fakegrok`).
//!
//! **Our own record layer.** MbedTLS does the handshake. A TLS 1.3 connection with
//! ChaCha20-Poly1305 is then carried on by `crates/tlsrec` ([`Own`]): the application traffic
//! secrets come from MbedTLS's key-export callback, the session gives the socket back, and the
//! records are opened in place in the radio's frames (`netrun::reader::RxState`; each record's
//! tag is checked as it arrives, `docs/decisions/tls-tag-in-stream.md`) — in `read` on this core, or, for a call, on the APP core as the frames arrive
//! (`RxOffload`, `netrun::reader`). Other connections (TLS 1.2, AES-GCM) stay with MbedTLS.
//!
//! **Session resumption** (TLS 1.3, connections of our record layer). The server's
//! NewSessionTickets arrive after the handshake, so our reader takes them (`Own::read`, on this
//! core: a call's offloaded reader leaves them out) and keeps them in [`tickets`] (PSRAM) per
//! host and port, with the PSK each stands for (from the connection's resumption master
//! secret, read from MbedTLS when its handshake ends). The next connection to that host and
//! port offers the newest one (`psk_dhe_ke`: the ECDHE share is still made, so the keys stay
//! forward-secret; the certificate chain and the server's signature are what is saved); a
//! ticket is used once and not after its lifetime. A server that does not take it answers
//! with a full handshake in the same connection (certificate verified as always); a resumed
//! handshake that fails is dialled again with a full one, the host's tickets forgotten.
use alloc::{boxed::Box, ffi::CString, vec, vec::Vec};
use core::{
    ffi::{CStr, c_int, c_void},
    net::Ipv4Addr,
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
};

use embassy_time::{Duration, with_timeout};
use embedded_io_async::{ErrorType, Read, Write};
use mbedtls_rs::{
    Certificate, ClientSessionConfig, Session, SessionConfig, SessionError, TlsReference,
    TlsVersion, X509, sys,
};
use station::platform::{Connection, Endpoint, Net, NetError, Security};

use super::tcp::{self, Socket};
use super::tickets;
use grokvoice::{PlainRx, RxOffload};
use netrun::reader::{self, Adv, Job, Plain, RxState};

/// TLS 1.3 connections with ChaCha20-Poly1305 are carried on by our own record layer after the
/// handshake (bring-up: `owntls on|off`).
pub static OWN_TLS: AtomicBool = AtomicBool::new(true);
/// A call's receive side runs on the APP core, in the frames as they arrive (bring-up:
/// `rxcore on|off`).
pub static RX_CORE: AtomicBool = AtomicBool::new(true);
/// The groups a TLS handshake offers: P-256, then P-384; not X25519, MbedTLS's first choice.
/// MbedTLS makes a P-256 key share with its static tables of the generator in 56 ms on the
/// board, an X25519 one in 120 ms (the shared secret takes ~115 ms with either). X25519 is
/// left out, not put second: the voice host answers a P-256 share with a HelloRetryRequest
/// for X25519 when it is offered (both shares made, a round trip more: 980 ms instead of
/// 900). P-256 is the group every TLS 1.3 server must implement. Board 1, voice host, five
/// interleaved handshakes each: 827–843 ms against 889–914 ms
/// (`docs/decisions/tls-handshake.md`). Bring-up: `p256first off` gives MbedTLS's list again.
pub static P256_FIRST: AtomicBool = AtomicBool::new(true);
static P256_GROUPS: [mbedtls_rs::TlsGroup; 2] = [
    mbedtls_rs::TlsGroup::Secp256r1,
    mbedtls_rs::TlsGroup::Secp384r1,
];
/// Kept session tickets are offered (bring-up: `tlsresume on|off`).
pub static RESUME: AtomicBool = AtomicBool::new(true);
/// The TLS 1.3 key exchanges a handshake offers (`MBEDTLS_SSL_TLS1_3_KEY_EXCHANGE_MODE_*`):
/// a full handshake with ECDHE, a resumption with ECDHE (`psk_dhe_ke`); not a resumption
/// without it (`psk_ke`: no forward secrecy). Bring-up: `pskmode dhe|ke|both`.
pub static KEX_MODES: AtomicU8 = AtomicU8::new(
    (sys::MBEDTLS_SSL_TLS1_3_KEY_EXCHANGE_MODE_EPHEMERAL
        | sys::MBEDTLS_SSL_TLS1_3_KEY_EXCHANGE_MODE_PSK_EPHEMERAL) as u8,
);

/// All trust roots as one NUL-terminated PEM bundle (assembled by build.rs).
static ROOTS_PEM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/roots.pem"));

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const IO_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct EspNet {
    tls: TlsReference<'static>,
    roots: Certificate<'static>,
}

impl EspNet {
    /// `tls`: the program's one MbedTLS instance.
    pub fn new(tls: TlsReference<'static>) -> Self {
        let pem = CStr::from_bytes_with_nul(ROOTS_PEM).expect("roots.pem is NUL-terminated");
        // parsed once into MbedTLS's representation (on its heap; cloning shares it)
        let roots = Certificate::new(X509::PEM(pem)).expect("trust roots parse");
        Self { tls, roots }
    }

    async fn resolve(&self, host: &str) -> Result<Ipv4Addr, NetError> {
        if let Ok(ip) = host.parse::<Ipv4Addr>() {
            return Ok(ip);
        }
        let id = esp_hal::rng::Rng::new().random() as u16;
        netrun::ip::lookup(host, id).await.map_err(|e| {
            log::warn!("net: DNS {host}: {e:?}");
            NetError::Dns
        })
    }
}

/// The TCP socket as a TLS session (and a plain connection) uses it: `flush` hands the data to
/// the stack and returns; it does **not** wait for the peer's acknowledgement.
///
/// (With smoltcp the wait could last forever: it dropped every segment that did not fit its
/// receive window before it looked at the acknowledgement number in it, so while this side
/// did not read and the peer had more to send, nothing this side sent was ever seen as
/// acknowledged — a call told to interrupt the bot hung in m5emu. Our TCP looks at the
/// acknowledgement of every acceptable segment, but a caller still has no reason to wait.)
struct Tcp(
    Socket,
    /// Bench builds: the instruments on the socket (`crate::probe::conn`).
    #[cfg(feature = "bringup")]
    crate::probe::conn::Conn,
);

impl ErrorType for Tcp {
    type Error = tcp::Error;
}

impl Read for Tcp {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        #[cfg(feature = "bringup")]
        return self.1.read(&mut self.0, buf).await;
        #[cfg(not(feature = "bringup"))]
        self.0.read(buf).await
    }
}

impl Write for Tcp {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        #[cfg(feature = "bringup")]
        return self.1.write(&mut self.0, buf).await;
        #[cfg(not(feature = "bringup"))]
        self.0.write(buf).await
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// A TLS session with everything it borrows. Field order is drop order: session first.
struct TlsConn {
    session: Session<'static, Tcp>,
    _names: Vec<CString>,
    _alpn: Vec<&'static CStr>,
}

/// An open connection.
pub struct Conn(Inner);

enum Inner {
    Plain(Socket),
    Tls(Box<TlsConn>),
    Own(Box<Own>),
}

/// Plaintext of one record we send at most (a call's microphone frame is 2.7 kB).
const OUT_PLAIN: usize = 4096;

/// A TLS 1.3 connection (ChaCha20-Poly1305) carried on by our own record layer after MbedTLS's
/// handshake.
pub struct Own {
    sock: Socket,
    w: tlsrec::Writer,
    /// What is being sent: our KeyUpdate if one is owed, and one record; how far it is
    /// written; the plaintext it carries (a cancelled `write` is completed by the next one,
    /// which reports it: MbedTLS's "call again with the same data").
    out: Vec<u8>,
    out_len: usize,
    out_at: usize,
    out_plain: Option<usize>,
    /// The receive side while it runs here (`None` while offloaded).
    rx: Option<Box<RxState>>,
    /// While offloaded: the job on the APP core and the platform's job in it (internal RAM).
    job: Option<(*mut Job, *mut dyn Plain)>,
    /// The peer asked for our KeyUpdate.
    update_owed: bool,
    /// A received record failed its tag: `close` sends this fatal alert, not close_notify.
    alert: Option<u8>,
    /// Where the server's session tickets are kept, and the secret they derive from.
    tickets: Option<tickets::From>,
}

/// The `grokvoice` side of an offloaded receive side.
struct Adapter<J>(J);

impl<J: PlainRx> Plain for Adapter<J> {
    fn feed(&mut self, data: &mut [u8]) -> usize {
        self.0.feed(data)
    }

    fn end(&mut self, failed: bool) {
        self.0.end(failed)
    }

    fn room(&mut self) -> usize {
        self.0.room()
    }
}

impl Own {
    fn new(
        sock: Socket,
        client: &tlsrec::Secret,
        server: &tlsrec::Secret,
        ahead: Option<u8>,
        tickets: Option<tickets::From>,
    ) -> Self {
        let mut rx = Box::new(RxState::new(tlsrec::Reader::new(server)));
        if let Some(b) = ahead {
            // (the first byte of the next record's header, read ahead by MbedTLS's session)
            let _ = rx.rec.step(&mut [b]);
        }
        Self {
            sock,
            w: tlsrec::Writer::new(client),
            out: vec![0u8; OUT_PLAIN + 2 * tlsrec::OVERHEAD + 8],
            out_len: 0,
            out_at: 0,
            out_plain: None,
            rx: Some(rx),
            job: None,
            update_owed: false,
            alert: None,
            tickets,
        }
    }

    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let Some(st) = self.rx.as_mut() else {
            // (offloaded: everything goes to the job)
            return Ok(0);
        };
        loop {
            let mut n = 0;
            st.deliver(&mut |d| {
                let k = d.len().min(buf.len() - n);
                buf[n..n + k].copy_from_slice(&d[..k]);
                n += k;
                k
            });
            if n > 0 {
                return Ok(n);
            }
            if st.rec.take_update_request() {
                self.update_owed = true;
            }
            match st.advance() {
                Ok(Adv::Ready) => {
                    if let Some(from) = &self.tickets {
                        from.keep(&st.rec);
                    }
                }
                Ok(Adv::NeedSeg) => match self.sock.read_seg().await {
                    Ok(Some(seg)) => st.set_seg(seg),
                    // (a clean end only between records: never inside one)
                    Ok(None) => {
                        return st.rec.end().map(|()| 0).map_err(|e| {
                            log::warn!("{e}");
                            NetError::Tls
                        });
                    }
                    Err(e) => return Err(tcp_err(e)),
                },
                Ok(Adv::Done(seg)) => drop(seg),
                Ok(Adv::Closed) => return Ok(0),
                Err(e) => {
                    log::warn!("{e}");
                    if e == tlsrec::Error::BadRecordMac {
                        self.alert = Some(tlsrec::ALERT_BAD_RECORD_MAC);
                    }
                    return Err(NetError::Tls);
                }
            }
        }
    }

    /// The rest of a record being sent.
    async fn send_out(&mut self) -> Result<(), NetError> {
        while self.out_at < self.out_len {
            let k = self
                .sock
                .write(&self.out[self.out_at..self.out_len])
                .await
                .map_err(tcp_err)?;
            self.out_at += k;
        }
        Ok(())
    }

    async fn write(&mut self, data: &[u8]) -> Result<usize, NetError> {
        if data.is_empty() {
            return Ok(0);
        }
        if self.out_plain.is_none() {
            let asked = self
                .job
                // SAFETY: installed until `take_back`; an atomic
                .map(|(j, _)| unsafe { (*j).update_requested.swap(false, Ordering::AcqRel) })
                .unwrap_or(false);
            let mut len = 0;
            if core::mem::take(&mut self.update_owed) | asked {
                len = self.w.key_update(false, &mut self.out);
            }
            let n = data.len().min(OUT_PLAIN);
            len += self.w.seal(23, &data[..n], &mut self.out[len..]);
            self.out_len = len;
            self.out_at = 0;
            self.out_plain = Some(n);
        }
        self.send_out().await?;
        Ok(self.out_plain.take().unwrap_or(0))
    }

    async fn close(&mut self) {
        let job_alert = self
            .job
            // SAFETY: installed until `take_back`; an atomic
            .map(|(j, _)| unsafe { (*j).alert.load(Ordering::Acquire) })
            .filter(|&a| a != 0);
        let alert = self.alert.or(job_alert);
        let _ = with_timeout(Duration::from_secs(2), async {
            self.send_out().await?;
            self.out_plain = None;
            self.out_len = match alert {
                Some(a) => self.w.fatal_alert(a, &mut self.out),
                None => self.w.close_notify(&mut self.out),
            };
            self.out_at = 0;
            self.send_out().await
        })
        .await;
        self.sock.close();
        let _ = with_timeout(Duration::from_secs(2), self.sock.flush()).await;
    }

    /// Ends an offload: the APP core lets go of the job, its frames go back to the radio.
    fn take_back(&mut self) {
        let Some((job, plain)) = self.job.take() else {
            return;
        };
        let old = reader::swap_job(core::ptr::null_mut());
        debug_assert_eq!(old, job);
        // SAFETY: made by `offload` from boxes; the APP core holds neither any more
        unsafe {
            let mut job = Box::from_raw(job);
            drop(job.rx.take_seg());
            drop(Box::from_raw(plain));
        }
        self.sock.stop_feed();
    }
}

impl Drop for Own {
    fn drop(&mut self) {
        self.take_back();
    }
}

/// A connection of our record layer. Not inlined: its 1.4 kB receive state is built on this
/// function's stack, not in the frame of the handshake, which MbedTLS's deep call chain sits on.
/// (In PSRAM: only this core reads and writes it; the receive state that the APP core runs
/// moves to internal RAM when a call offloads it.)
#[inline(never)]
fn own_conn(
    sock: Socket,
    client: &tlsrec::Secret,
    server: &tlsrec::Secret,
    ahead: Option<u8>,
    tickets: Option<tickets::From>,
) -> Conn {
    Conn(Inner::Own(crate::mem::external_box(Own::new(
        sock, client, server, ahead, tickets,
    ))))
}

/// The job of an offloaded receive side, in internal RAM (not inlined: see `own_conn`).
#[inline(never)]
fn make_job(rx: Box<RxState>, plain: *mut dyn Plain) -> *mut Job {
    Box::into_raw(crate::mem::internal_box(Job::new(*rx, plain)))
}

/// What MbedTLS's key-export callback hands over: the application traffic secrets.
#[derive(Default)]
struct Secrets {
    client: Option<tlsrec::Secret>,
    server: Option<tlsrec::Secret>,
}

unsafe extern "C" fn export_keys(
    p: *mut c_void,
    ty: sys::mbedtls_ssl_key_export_type,
    secret: *const core::ffi::c_uchar,
    len: usize,
    _client_random: *const core::ffi::c_uchar,
    _server_random: *const core::ffi::c_uchar,
    _prf: sys::mbedtls_tls_prf_types,
) {
    if len != 32 {
        return;
    }
    // SAFETY: `p` is the `Secrets` of the handshake in progress; `secret` has `len` bytes
    let (s, v) = unsafe {
        (
            &mut *(p as *mut Secrets),
            core::slice::from_raw_parts(secret, len),
        )
    };
    let mut k = [0u8; 32];
    k.copy_from_slice(v);
    match ty {
        sys::mbedtls_ssl_key_export_type_MBEDTLS_SSL_KEY_EXPORT_TLS1_3_CLIENT_APPLICATION_TRAFFIC_SECRET => s.client = Some(k),
        sys::mbedtls_ssl_key_export_type_MBEDTLS_SSL_KEY_EXPORT_TLS1_3_SERVER_APPLICATION_TRAFFIC_SECRET => s.server = Some(k),
        _ => {}
    }
}

fn tcp_err(e: tcp::Error) -> NetError {
    match e {
        tcp::Error::TimedOut => NetError::Timeout,
        _ => NetError::Closed,
    }
}

fn tls_err(e: SessionError) -> NetError {
    match e {
        SessionError::Io(_) => NetError::Closed,
        SessionError::MbedTls(e) => {
            log::warn!("tls: {e}");
            // -0x2700 MBEDTLS_ERR_X509_CERT_VERIFY_FAILED covers chain, name and date failures
            if alloc::format!("{e:?}").contains("2700") {
                NetError::Certificate
            } else {
                NetError::Tls
            }
        }
    }
}

impl ErrorType for Conn {
    type Error = NetError;
}

impl Read for Conn {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        match &mut self.0 {
            Inner::Plain(s) => {
                #[cfg(feature = "bringup")]
                let (t, fill) = (tracehook::now(), s.recv_queue());
                let r = s.read(buf).await.map_err(tcp_err);
                #[cfg(feature = "bringup")]
                if let (Ok(n), true) = (&r, t != 0) {
                    let port = s.local_port();
                    let (n, wait) = (*n as u32, tracehook::since(t));
                    tracehook::ev(tracehook::kind::SOCK_READ, port, n, fill as u32, wait);
                }
                r
            }
            Inner::Tls(t) => {
                #[cfg(feature = "bringup")]
                let t0 = tracehook::now();
                let r = match with_timeout(IO_TIMEOUT, t.session.read(buf)).await {
                    Ok(r) => r.map_err(tls_err),
                    Err(_) => Err(NetError::Timeout),
                };
                #[cfg(feature = "bringup")]
                if let (Ok(n), true) = (&r, t0 != 0) {
                    let port = t.session.stream().1.port();
                    let (n, took) = (*n as u32, tracehook::since(t0));
                    tracehook::ev(tracehook::kind::TLS_PLAIN, port, n, 0, took);
                }
                r
            }
            // (no timer of its own: a peer that goes silent with our data unacknowledged ends
            // the connection after TCP's user timeout, as for a plain connection)
            Inner::Own(o) => o.read(buf).await,
        }
    }
}

impl Write for Conn {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, NetError> {
        match &mut self.0 {
            Inner::Plain(s) => s.write(buf).await.map_err(tcp_err),
            Inner::Tls(t) => {
                #[cfg(feature = "bringup")]
                let t0 = tracehook::now();
                let r = t.session.write(buf).await.map_err(tls_err);
                #[cfg(feature = "bringup")]
                if let (Ok(n), true) = (&r, t0 != 0) {
                    let port = t.session.stream().1.port();
                    let (n, took) = (*n as u32, tracehook::since(t0));
                    tracehook::ev(tracehook::kind::TLS_WRITE, port, n, 0, took);
                }
                r
            }
            Inner::Own(o) => o.write(buf).await,
        }
    }

    async fn flush(&mut self) -> Result<(), NetError> {
        match &mut self.0 {
            // (written data is with the stack, which sends it: no wait for the peer, see `Tcp`)
            Inner::Plain(_) | Inner::Own(_) => Ok(()),
            Inner::Tls(t) => t.session.flush().await.map_err(tls_err),
        }
    }
}

impl Conn {
    /// Bring-up: the TCP connection under a plain connection (the zero-copy reader of `nget
    /// raw`).
    #[cfg(all(feature = "bringup", feature = "wifi-radio"))]
    pub fn plain_socket(&mut self) -> Option<&mut Socket> {
        match &mut self.0 {
            Inner::Plain(s) => Some(s),
            Inner::Tls(_) | Inner::Own(_) => None,
        }
    }
}

impl Connection for Conn {
    async fn close(&mut self) {
        match &mut self.0 {
            Inner::Plain(s) => {
                s.close();
                let _ = with_timeout(Duration::from_secs(2), s.flush()).await;
            }
            Inner::Tls(t) => {
                let _ = with_timeout(Duration::from_secs(2), t.session.close()).await;
                // let the last records (the close alert) out before the socket goes
                let sock = &mut t.session.stream().0;
                sock.close();
                let _ = with_timeout(Duration::from_secs(2), sock.flush()).await;
            }
            Inner::Own(o) => o.close().await,
        }
    }
}

#[allow(unsafe_code)]
impl RxOffload for Conn {
    /// A connection of our own record layer hands its in-order segments to the APP core's
    /// reader as they arrive; `job` runs there, in internal RAM.
    unsafe fn offload<J: PlainRx + Send>(&mut self, job: J) -> Result<(), J> {
        let Inner::Own(own) = &mut self.0 else {
            return Err(job);
        };
        if !RX_CORE.load(Ordering::Relaxed) || own.job.is_some() || own.rx.is_none() {
            return Err(job);
        }
        if !own.sock.start_feed() {
            return Err(job);
        }
        let plain: Box<dyn Plain + Send + '_> = crate::mem::internal_box(Adapter(job));
        // SAFETY: the caller keeps what the job refers to valid until `take_back` (or the
        // connection is dropped), which drops the job after the APP core has let go of it
        let plain: Box<dyn Plain + Send + 'static> = unsafe { core::mem::transmute(plain) };
        let plain: *mut dyn Plain = Box::into_raw(plain);
        let job = make_job(own.rx.take().expect("checked"), plain);
        if !crate::mem::is_internal(job) {
            log::warn!("tls reader: the job is in PSRAM (internal RAM exhausted)");
        }
        own.job = Some((job, plain));
        reader::swap_job(job);
        Ok(())
    }

    fn take_back(&mut self) {
        if let Inner::Own(own) = &mut self.0 {
            own.take_back();
        }
    }
}

/// What a TLS connection offers first: ChaCha20-Poly1305 as the only suite of TLS 1.3, then
/// the TLS 1.2 suites of the build in MbedTLS's own order.
///
/// Measured on a Core2 (`cbench`, docs/decisions/tls-handshake.md): ChaCha20-Poly1305 opens
/// 3.3 MB/s, AES-GCM 0.5 MB/s — and in some images a third of that, by where the linker
/// happens to put AES's tables and code in the cache the flash shares with PSRAM. A host
/// that follows the client's order takes ChaCha20 anyway (the call's host); a host with an
/// order of its own takes AES whenever it is offered (the API host: it had to be left out).
/// A host that speaks TLS 1.3 without ChaCha20 refuses this offer (Azure's hosts do; they do
/// not fall back to TLS 1.2): `connect` then dials once more with MbedTLS's whole list.
static CHACHA_FIRST: [core::ffi::c_int; 8] = [
    sys::MBEDTLS_TLS1_3_CHACHA20_POLY1305_SHA256 as _,
    sys::MBEDTLS_TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256 as _,
    sys::MBEDTLS_TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256 as _,
    sys::MBEDTLS_TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384 as _,
    sys::MBEDTLS_TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384 as _,
    sys::MBEDTLS_TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256 as _,
    sys::MBEDTLS_TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256 as _,
    0,
];

impl EspNet {
    /// A connected TCP socket.
    async fn dial(&self, addr: Ipv4Addr, to: &Endpoint<'_>) -> Result<Socket, NetError> {
        // (a connection the peer leaves without an acknowledgement for a minute ends: the
        // TCP's user timeout, `nettcp::Config::user_timeout_ms`)
        let rng = esp_hal::rng::Rng::new();
        let random = [rng.random(), rng.random()];
        match with_timeout(CONNECT_TIMEOUT, Socket::connect(addr, to.port, random)).await {
            Ok(Ok(sock)) => {
                #[cfg(feature = "bringup")]
                crate::probe::conn::dialed(&sock, to.host);
                Ok(sock)
            }
            Ok(Err(tcp::Error::NoSlot)) => {
                log::warn!(
                    "net: no socket left for {}:{} ({} are open)",
                    to.host,
                    to.port,
                    tcp::MAX_CONNS
                );
                Err(NetError::Connect)
            }
            Ok(Err(e)) => {
                log::warn!("net: connect {}:{}: {e:?}", to.host, to.port);
                Err(NetError::Connect)
            }
            Err(_) => Err(NetError::Timeout),
        }
    }

    /// The TLS handshake on a connected socket, resuming `resume` if given; with whether it
    /// resumed. The `bool` of an error: the peer ended the handshake (it was not the
    /// certificate, and not a timeout).
    async fn handshake(
        &self,
        sock: Socket,
        to: &Endpoint<'_>,
        alpn: &[&str],
        suites: Option<&'static [core::ffi::c_int]>,
        resume: Option<&mbedtls_rs::SavedSession>,
    ) -> Result<(Conn, bool), (NetError, bool)> {
        // names MbedTLS keeps pointers to for the life of the session
        let mut names = Vec::with_capacity(1 + alpn.len());
        names.push(CString::new(to.host).map_err(|_| (NetError::Tls, false))?);
        for p in alpn {
            names.push(CString::new(*p).map_err(|_| (NetError::Tls, false))?);
        }
        // SAFETY: the CStrings are heap allocations owned by the connection and outlive the
        // session (see `TlsConn`'s field order); moving the Vec does not move them.
        let refs: Vec<&'static CStr> = names
            .iter()
            .map(|c| unsafe { &*(c.as_c_str() as *const CStr) })
            .collect();
        let alpn_refs: Vec<&'static CStr> = refs[1..].to_vec();
        let mut cfg = ClientSessionConfig::new();
        cfg.ca_chain = Some(self.roots.clone());
        cfg.server_name = Some(refs[0]);
        cfg.min_version = TlsVersion::Tls1_2;
        cfg.ciphersuites = suites;
        if P256_FIRST.load(Ordering::Relaxed) {
            cfg.key_exchange_groups = Some(&P256_GROUPS);
        }
        // SAFETY: as above; the slice lives in `TlsConn::_alpn`
        let alpn_slice: &'static [&'static CStr] =
            unsafe { &*(alpn_refs.as_slice() as *const [&'static CStr]) };
        if !alpn_slice.is_empty() {
            cfg.alpn_protocols = Some(alpn_slice);
        }
        let cfg = SessionConfig::Client(cfg);
        #[cfg(feature = "bringup")]
        let probe = crate::probe::conn::Conn::new(&sock, to.host);
        let tcp = Tcp(
            sock,
            #[cfg(feature = "bringup")]
            probe,
        );
        let session = Session::new(self.tls, tcp, &cfg).map_err(|e| (tls_err(e), false))?;
        let mut conn = Box::new(TlsConn {
            session,
            _names: names,
            _alpn: alpn_refs,
        });
        #[cfg(feature = "bringup")]
        {
            let ctx = conn.session.ssl_context_ptr();
            conn.session.stream().1.prof().start(ctx);
        }
        let mut secrets = Box::new(Secrets::default());
        // SAFETY: `secrets` outlives the handshake; the callback is cleared right after it
        unsafe {
            sys::mbedtls_ssl_set_export_keys_cb(
                conn.session.ssl_context_ptr(),
                Some(export_keys),
                &mut *secrets as *mut Secrets as *mut c_void,
            )
        };
        // SAFETY: the session's own configuration (not shared), before its handshake
        unsafe {
            let ctx = conn.session.ssl_context_ptr();
            sys::mbedtls_ssl_conf_tls13_key_exchange_modes(
                (*ctx).private_conf as *mut sys::mbedtls_ssl_config,
                c_int::from(KEX_MODES.load(Ordering::Relaxed)),
            );
        }
        let done = match resume {
            Some(saved) => {
                with_timeout(HANDSHAKE_TIMEOUT, conn.session.connect_with_session(saved)).await
            }
            None => with_timeout(HANDSHAKE_TIMEOUT, conn.session.connect()).await,
        };
        // SAFETY: as above
        unsafe {
            sys::mbedtls_ssl_set_export_keys_cb(
                conn.session.ssl_context_ptr(),
                None,
                core::ptr::null_mut(),
            )
        };
        #[cfg(feature = "bringup")]
        conn.session
            .stream()
            .1
            .prof()
            .report(to.host, matches!(done, Ok(Ok(()))));
        match done {
            Ok(Ok(())) => {
                #[cfg(feature = "bringup")]
                log::info!(
                    "tls: {}: {:?}, {:?}",
                    to.host,
                    conn.session.tls_version(),
                    conn.session.tls_ciphersuite()
                );
                let chacha13 = conn.session.tls_version() == Some(TlsVersion::Tls1_3)
                    && conn
                        .session
                        .tls_ciphersuite()
                        .is_some_and(|c| c.to_bytes().windows(8).any(|w| w == b"CHACHA20"));
                // SAFETY: the context after its handshake: the session it negotiated
                let (resumed, from) = unsafe {
                    let s = &*(*conn.session.ssl_context_ptr()).private_session;
                    // (a session resumed with a PSK has no peer certificate: none was sent)
                    let resumed = s.private_peer_cert.is_null();
                    let rms = &s.private_app_secrets.resumption_master_secret;
                    let from = chacha13.then(|| {
                        tickets::From::new(to.host, to.port, s.private_ciphersuite, &rms[..32])
                    });
                    (resumed, from.flatten())
                };
                if let (true, true, Some(client), Some(server)) = (
                    OWN_TLS.load(Ordering::Relaxed),
                    chacha13,
                    secrets.client,
                    secrets.server,
                ) {
                    // (the names MbedTLS points to go after the session)
                    let TlsConn {
                        session,
                        _names,
                        _alpn,
                    } = *conn;
                    let (tcp, ahead) = session.into_stream();
                    drop((_alpn, _names));
                    return Ok((own_conn(tcp.0, &client, &server, ahead, from), resumed));
                }
                Ok((Conn(Inner::Tls(conn)), resumed))
            }
            Ok(Err(e)) => {
                let why = conn.session.tls_verification_details();
                if why != 0 && why != u32::MAX {
                    log::warn!(
                        "tls: {}: {} (flags {why:#x})",
                        to.host,
                        super::tlsclock::verify_text(why)
                    );
                }
                let e = tls_err(e);
                let refused = e != NetError::Certificate;
                Err((e, refused))
            }
            Err(_) => Err((NetError::Timeout, false)),
        }
    }
}

impl Net for EspNet {
    type Conn = Conn;

    async fn connect(&self, to: &Endpoint<'_>) -> Result<Conn, NetError> {
        if netrun::ip::config().is_none() {
            return Err(NetError::Offline);
        }
        #[cfg(feature = "bringup")]
        let t0 = embassy_time::Instant::now();
        let addr = self.resolve(to.host).await?;
        #[cfg(feature = "bringup")]
        let t1 = embassy_time::Instant::now();
        let sock = self.dial(addr, to).await?;
        let alpn = match to.security {
            Security::Plain => return Ok(Conn(Inner::Plain(sock))),
            Security::Tls { alpn } => alpn,
        };
        #[cfg(feature = "bringup")]
        let mut t2 = embassy_time::Instant::now();
        let mut sock = Some(sock);
        let offer = if RESUME.load(Ordering::Relaxed) {
            tickets::offer(to.host, to.port)
        } else {
            None
        };
        if let Some(saved) = offer {
            let s = sock.take().expect("the socket");
            match self
                .handshake(s, to, alpn, Some(&CHACHA_FIRST), Some(&saved))
                .await
            {
                Ok((conn, _resumed)) => {
                    #[cfg(feature = "bringup")]
                    log::info!(
                        "net: {}: DNS {} ms, TCP {} ms, TLS {} ms ({})",
                        to.host,
                        (t1 - t0).as_millis(),
                        (t2 - t1).as_millis(),
                        t2.elapsed().as_millis(),
                        if _resumed { "resumed" } else { "full" }
                    );
                    return Ok(conn);
                }
                Err((NetError::Timeout, _)) => return Err(NetError::Timeout),
                Err((e, _)) => {
                    // (the ticket was taken; the others of the host go too: the full
                    // handshake brings new ones)
                    tickets::forget(to.host, to.port);
                    log::warn!(
                        "tls: {}: resuming the session failed ({e}): a full handshake",
                        to.host
                    );
                    sock = Some(self.dial(addr, to).await?);
                    #[cfg(feature = "bringup")]
                    {
                        t2 = embassy_time::Instant::now();
                    }
                }
            }
        }
        let sock = sock.expect("the socket");
        match self
            .handshake(sock, to, alpn, Some(&CHACHA_FIRST), None)
            .await
        {
            Ok((conn, _)) => {
                // (bring-up: where a connection's setup goes)
                #[cfg(feature = "bringup")]
                log::info!(
                    "net: {}: DNS {} ms, TCP {} ms, TLS {} ms (full)",
                    to.host,
                    (t1 - t0).as_millis(),
                    (t2 - t1).as_millis(),
                    t2.elapsed().as_millis()
                );
                Ok(conn)
            }
            Err((e, false)) => Err(e),
            Err((_, true)) => {
                log::info!(
                    "tls: {}: no handshake with ChaCha20-Poly1305 as the only suite of TLS 1.3: once more with every suite",
                    to.host
                );
                let sock = self.dial(addr, to).await?;
                self.handshake(sock, to, alpn, None, None)
                    .await
                    .map(|(c, _)| c)
                    .map_err(|(e, _)| e)
            }
        }
    }
}
