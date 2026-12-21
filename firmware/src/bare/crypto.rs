//! TLS on this chip, from the console:
//!
//! * `crypto` — what a session's crypto costs, in CPU cycles (`mcycle`) and instructions
//!   (`minstret`), interrupts masked: the record cipher as the station runs it (`chachapoly`'s
//!   portable Rust: ChaCha20, Poly1305, the one-pass AEAD that `tlsrec` opens records with),
//!   AES-GCM and SHA-256 through MbedTLS, the key shares MbedTLS makes (P-256, X25519) and the
//!   WiFi setup's X25519 (`sonic`, curve25519-dalek). 16 kB records in internal RAM.
//! * `tls` — a TLS 1.3 handshake inside the image: MbedTLS as the client (the station's suite
//!   and key share, the certificate checked against a CA) and as the server (`loopback/`: a
//!   test CA and key nothing else trusts), over a pipe in memory. Then the station's record
//!   layer on the client's traffic secrets: `tlsrec` opens what the server's MbedTLS sealed, in
//!   pieces as TCP would bring them, and seals what the server's MbedTLS reads. MbedTLS's self
//!   tests of the ciphers come first.
//!
//! The results go to the log, one line each, `crypto:` and `tls:` in front.
use alloc::{boxed::Box, collections::VecDeque, vec, vec::Vec};
use core::{
    cell::RefCell,
    ffi::{CStr, c_int, c_void},
    mem::zeroed,
    task::{Poll, Waker},
};

use mbedtls_rs::{
    Authentication, Certificate, ClientSessionConfig, Credentials, PrivateKey, ServerSessionConfig,
    Session, SessionConfig, Tls, TlsGroup, TlsVersion, X509, sys,
};

/// One record: the largest a TLS peer sends.
const RECORD: usize = 16384;

/// The test CA, the server's certificate (signed by it) and its key: nothing outside this
/// image trusts them.
const CA: &CStr = pem(concat!(include_str!("loopback/ca.pem"), "\0"));
const SERVER_CERT: &CStr = pem(concat!(include_str!("loopback/server.pem"), "\0"));
const SERVER_KEY: &CStr = pem(concat!(include_str!("loopback/server.key"), "\0"));

const fn pem(text: &str) -> &CStr {
    match CStr::from_bytes_with_nul(text.as_bytes()) {
        Ok(c) => c,
        Err(_) => panic!("a PEM file with a NUL in it"),
    }
}
const SERVER_NAME: &CStr = c"loopback.station";

/// The station's TLS 1.3 suite (`tlsrec` carries its records) and key share.
static SUITES: [c_int; 2] = [sys::MBEDTLS_TLS1_3_CHACHA20_POLY1305_SHA256 as c_int, 0];
static GROUPS: [TlsGroup; 1] = [TlsGroup::Secp256r1];

/// Runs a console line if it is one of this module's.
pub async fn exec(line: &str) -> bool {
    match line.trim() {
        "crypto" => bench(),
        "tls" => {
            selftests();
            match loopback().await {
                Ok(()) => log::info!("tls: loopback ok"),
                Err(e) => log::error!("tls: loopback FAILED: {e}"),
            }
        }
        _ => return false,
    }
    true
}

// =============================================================================================
// counting

/// (cycles, instructions) of this core.
#[inline(always)]
fn counters() -> (u32, u32) {
    let (c, i): (u32, u32);
    // SAFETY: reads of the machine counters, which the runtime leaves running
    unsafe {
        core::arch::asm!("csrr {0}, mcycle", "csrr {1}, minstret", out(reg) c, out(reg) i);
    }
    (c, i)
}

/// `f` with this core's interrupts masked: (cycles, instructions).
fn count(f: impl FnOnce()) -> (u32, u32) {
    critical_section::with(|_| {
        let (c0, i0) = counters();
        f();
        let (c1, i1) = counters();
        (c1.wrapping_sub(c0), i1.wrapping_sub(i0))
    })
}

/// One line: cycles and instructions per byte (`bytes` > 0) or per operation.
fn report(what: &str, bytes: usize, (c, i): (u32, u32)) {
    if bytes > 0 {
        let per = |n: u32| n as u64 * 100 / bytes as u64;
        let (pc, pi) = (per(c), per(i));
        log::info!(
            "crypto: {what}: {}.{:02} cycles/B, {}.{:02} instructions/B ({bytes} B)",
            pc / 100,
            pc % 100,
            pi / 100,
            pi % 100
        );
    } else {
        log::info!("crypto: {what}: {c} cycles, {i} instructions");
    }
}

// =============================================================================================
// `crypto`

fn bench() {
    let mut buf = crate::mem::internal_box([0x5au8; RECORD]);
    let p = buf.as_mut_ptr();
    let blocks = chachapoly::whole_blocks(p as usize, RECORD);
    let key = [0x42u8; 32];
    let nonce = [7u8; 12];

    // ---- the record cipher of the station's TLS 1.3 records (chachapoly, portable Rust)
    let mut st = chachapoly::state(&key, 1, &nonce);
    // SAFETY: `blocks` whole blocks of `buf`
    report(
        "ChaCha20 (chachapoly)",
        blocks * 64,
        count(|| unsafe { chachapoly::xor_in_place(&mut st, p, blocks) }),
    );
    let (r, s) = chachapoly::poly_key(&key);
    let mut acc = [0u32; 5];
    report(
        "Poly1305 (chachapoly)",
        RECORD,
        count(|| chachapoly::poly_blocks(&r, &mut acc, &buf[..])),
    );
    let mut st = chachapoly::state(&key, 1, &nonce);
    let mut acc = [0u32; 5];
    // SAFETY: as above
    report(
        "ChaCha20-Poly1305 open in place (tlsrec)",
        blocks * 64,
        count(|| unsafe { chachapoly::open_in_place(&mut st, &r, &mut acc, p, blocks) }),
    );
    core::hint::black_box(chachapoly::poly_tag(&acc, &s));

    // ---- MbedTLS: the AEADs of its cipher layer (the record layer's call), SHA-256
    for (name, kind, bits) in [
        (
            "AES-128-GCM seal (MbedTLS)",
            sys::mbedtls_cipher_type_t_MBEDTLS_CIPHER_AES_128_GCM,
            128,
        ),
        (
            "AES-256-GCM seal (MbedTLS)",
            sys::mbedtls_cipher_type_t_MBEDTLS_CIPHER_AES_256_GCM,
            256,
        ),
        (
            "ChaCha20-Poly1305 seal (MbedTLS, chachapoly underneath)",
            sys::mbedtls_cipher_type_t_MBEDTLS_CIPHER_CHACHA20_POLY1305,
            256,
        ),
    ] {
        // SAFETY: `p` holds RECORD bytes and room for nothing more: the tag goes elsewhere
        match unsafe { aead_seal(kind, bits, p) } {
            Some(n) => report(name, RECORD, n),
            None => log::warn!("crypto: {name}: not in this MbedTLS"),
        }
    }
    let mut digest = [0u8; 32];
    // SAFETY: valid input and output buffers
    report(
        "SHA-256 (MbedTLS)",
        RECORD,
        count(|| unsafe {
            sys::mbedtls_sha256(buf.as_ptr(), RECORD, digest.as_mut_ptr(), 0);
        }),
    );

    // ---- key shares: MbedTLS's (TLS), curve25519-dalek's (the WiFi setup by sound)
    for (name, id) in [
        ("P-256", sys::mbedtls_ecp_group_id_MBEDTLS_ECP_DP_SECP256R1),
        ("X25519", sys::mbedtls_ecp_group_id_MBEDTLS_ECP_DP_CURVE25519),
    ] {
        // SAFETY: MbedTLS's ECP API on contexts of this function
        match unsafe { ecdh(id) } {
            Some((keygen, shared)) => {
                report(&alloc::format!("{name} key pair (MbedTLS)"), 0, keygen);
                report(&alloc::format!("{name} shared secret (MbedTLS)"), 0, shared);
            }
            None => log::warn!("crypto: {name}: failed"),
        }
    }
    let mut seed = [0u8; 32];
    esp_hal::rng::Rng::new().read(&mut seed);
    report(
        "X25519 key pair (curve25519-dalek, sonic)",
        0,
        count(|| {
            core::hint::black_box(sonic::DeviceKey::from_secret_bytes(seed));
        }),
    );
}

/// One record sealed in place by MbedTLS's cipher layer: (cycles, instructions).
///
/// # Safety
/// `p` must be valid for `RECORD` bytes.
unsafe fn aead_seal(kind: sys::mbedtls_cipher_type_t, bits: c_int, p: *mut u8) -> Option<(u32, u32)> {
    unsafe {
        let info = sys::mbedtls_cipher_info_from_type(kind);
        if info.is_null() {
            return None;
        }
        let key = [0x42u8; 32];
        let (iv, ad) = ([7u8; 12], [0x17u8, 3, 3, 0x40, 0x10]);
        let mut ctx: sys::mbedtls_cipher_context_t = zeroed();
        sys::mbedtls_cipher_init(&mut ctx);
        let ok = sys::mbedtls_cipher_setup(&mut ctx, info) == 0
            && sys::mbedtls_cipher_setkey(
                &mut ctx,
                key.as_ptr(),
                bits,
                sys::mbedtls_operation_t_MBEDTLS_ENCRYPT,
            ) == 0;
        // (the ciphertext and its tag in a buffer of their own: the record stays as it was)
        let mut out = vec![0u8; RECORD + 16];
        let mut len = 0usize;
        let mut rc = -1;
        let n = count(|| {
            if ok {
                rc = sys::mbedtls_cipher_auth_encrypt_ext(
                    &mut ctx,
                    iv.as_ptr(),
                    iv.len(),
                    ad.as_ptr(),
                    ad.len(),
                    p,
                    RECORD,
                    out.as_mut_ptr(),
                    out.len(),
                    &mut len,
                    16,
                );
            }
        });
        sys::mbedtls_cipher_free(&mut ctx);
        (rc == 0).then_some(n)
    }
}

/// MbedTLS's RNG callback on the chip's RNG.
unsafe extern "C" fn rng(_: *mut c_void, out: *mut u8, len: usize) -> c_int {
    // SAFETY: MbedTLS hands a buffer of `len` bytes
    esp_hal::rng::Rng::new().read(unsafe { core::slice::from_raw_parts_mut(out, len) });
    0
}

/// A key pair and a shared secret on curve `id` (each side's): (key pair, shared secret).
///
/// # Safety
/// MbedTLS's ECP functions with contexts set up here.
unsafe fn ecdh(id: sys::mbedtls_ecp_group_id) -> Option<((u32, u32), (u32, u32))> {
    unsafe {
        let mut grp: sys::mbedtls_ecp_group = zeroed();
        let (mut d, mut q, mut d2, mut q2, mut z): (
            sys::mbedtls_mpi,
            sys::mbedtls_ecp_point,
            sys::mbedtls_mpi,
            sys::mbedtls_ecp_point,
            sys::mbedtls_ecp_point,
        ) = (zeroed(), zeroed(), zeroed(), zeroed(), zeroed());
        sys::mbedtls_ecp_group_init(&mut grp);
        sys::mbedtls_mpi_init(&mut d);
        sys::mbedtls_mpi_init(&mut d2);
        sys::mbedtls_ecp_point_init(&mut q);
        sys::mbedtls_ecp_point_init(&mut q2);
        sys::mbedtls_ecp_point_init(&mut z);
        let mut rc = [0; 4];
        rc[0] = sys::mbedtls_ecp_group_load(&mut grp, id);
        rc[1] = sys::mbedtls_ecp_gen_keypair(&mut grp, &mut d2, &mut q2, Some(rng), core::ptr::null_mut());
        let keygen = count(|| {
            rc[2] = sys::mbedtls_ecp_gen_keypair(&mut grp, &mut d, &mut q, Some(rng), core::ptr::null_mut());
        });
        let shared = count(|| {
            rc[3] = sys::mbedtls_ecp_mul(&mut grp, &mut z, &d, &q2, Some(rng), core::ptr::null_mut());
        });
        let ok = rc == [0; 4];
        if !ok {
            log::warn!("crypto: ECP: {rc:?}");
        }
        sys::mbedtls_ecp_point_free(&mut z);
        sys::mbedtls_ecp_point_free(&mut q2);
        sys::mbedtls_ecp_point_free(&mut q);
        sys::mbedtls_mpi_free(&mut d2);
        sys::mbedtls_mpi_free(&mut d);
        sys::mbedtls_ecp_group_free(&mut grp);
        ok.then_some((keygen, shared))
    }
}

// =============================================================================================
// `tls`

/// MbedTLS's own tests of the ciphers the sessions use (ChaCha20-Poly1305 runs `chachapoly`).
fn selftests() {
    // SAFETY: MbedTLS's self tests take no arguments but verbosity
    let results = unsafe {
        [
            ("SHA-256", sys::mbedtls_sha256_self_test(0)),
            ("AES", sys::mbedtls_aes_self_test(0)),
            ("GCM", sys::mbedtls_gcm_self_test(0)),
            ("ChaCha20", sys::mbedtls_chacha20_self_test(0)),
            ("Poly1305", sys::mbedtls_poly1305_self_test(0)),
            ("ChaCha20-Poly1305", sys::mbedtls_chachapoly_self_test(0)),
            ("ECP", sys::mbedtls_ecp_self_test(0)),
        ]
    };
    for (name, rc) in results {
        if rc == 0 {
            log::info!("tls: self test {name}: ok");
        } else {
            log::error!("tls: self test {name}: FAILED ({rc})");
        }
    }
}

// The self tests print only when told to, and run quiet here: the C library's output that
// they refer to is not there on this chip (the Xtensa images link newlib's).
#[unsafe(no_mangle)]
extern "C" fn printf(_format: *const core::ffi::c_char) -> c_int {
    0
}
#[unsafe(no_mangle)]
extern "C" fn puts(_text: *const core::ffi::c_char) -> c_int {
    0
}
#[unsafe(no_mangle)]
extern "C" fn putchar(c: c_int) -> c_int {
    c
}

/// One direction of the pipe: bytes written, waiting for the reader.
#[derive(Default)]
struct Queue {
    bytes: VecDeque<u8>,
    reader: Option<Waker>,
}

/// One end of a pipe in memory: reads from one queue, writes to the other.
struct End<'a> {
    rx: &'a RefCell<Queue>,
    tx: &'a RefCell<Queue>,
}

impl embedded_io_async::ErrorType for End<'_> {
    type Error = core::convert::Infallible;
}

impl embedded_io_async::Read for End<'_> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        core::future::poll_fn(|cx| {
            let mut q = self.rx.borrow_mut();
            if q.bytes.is_empty() {
                q.reader = Some(cx.waker().clone());
                return Poll::Pending;
            }
            let n = buf.len().min(q.bytes.len());
            for (d, s) in buf.iter_mut().zip(q.bytes.drain(..n)) {
                *d = s;
            }
            Poll::Ready(Ok(n))
        })
        .await
    }
}

impl embedded_io_async::Write for End<'_> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        let mut q = self.tx.borrow_mut();
        q.bytes.extend(buf);
        if let Some(w) = q.reader.take() {
            w.wake();
        }
        Ok(buf.len())
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// The application traffic secrets MbedTLS exports in a TLS 1.3 handshake.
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
    _: *const core::ffi::c_uchar,
    _: *const core::ffi::c_uchar,
    _: sys::mbedtls_tls_prf_types,
) {
    if len != 32 {
        return;
    }
    // SAFETY: `p` is the handshake's `Secrets`; `secret` has `len` bytes
    let (s, v) = unsafe { (&mut *(p as *mut Secrets), core::slice::from_raw_parts(secret, len)) };
    let k: tlsrec::Secret = v.try_into().unwrap();
    match ty {
        sys::mbedtls_ssl_key_export_type_MBEDTLS_SSL_KEY_EXPORT_TLS1_3_CLIENT_APPLICATION_TRAFFIC_SECRET => s.client = Some(k),
        sys::mbedtls_ssl_key_export_type_MBEDTLS_SSL_KEY_EXPORT_TLS1_3_SERVER_APPLICATION_TRAFFIC_SECRET => s.server = Some(k),
        _ => {}
    }
}

/// The chip's RNG as a `rand_core` source for MbedTLS (the loopback keeps no secret).
struct HwRng(esp_hal::rng::Rng);

impl rand_core::TryRng for HwRng {
    type Error = core::convert::Infallible;
    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        Ok(self.0.random())
    }
    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        Ok(u64::from(self.0.random()) << 32 | u64::from(self.0.random()))
    }
    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        self.0.read(dest);
        Ok(())
    }
}

impl rand_core::TryCryptoRng for HwRng {}

/// The handshake and the records both ways; an error says which step failed.
async fn loopback() -> Result<(), &'static str> {
    // the certificates' dates are checked: a station that does not know the time yet takes
    // this image's build time
    if crate::platform::clock::now_unix().is_none() {
        crate::platform::clock::set_unix(crate::tlsclock::build_unix());
    }
    static TLS: static_cell::StaticCell<Tls<'static>> = static_cell::StaticCell::new();
    static RNG: static_cell::StaticCell<HwRng> = static_cell::StaticCell::new();
    static mut STARTED: Option<&'static Tls<'static>> = None;
    // SAFETY: the console's task only
    let tls = unsafe {
        match *core::ptr::addr_of!(STARTED) {
            Some(t) => t,
            None => {
                crate::tlsclock::install();
                let rng = RNG.init(HwRng(esp_hal::rng::Rng::new()));
                let t: &'static Tls<'static> = TLS.init(Tls::new(rng).map_err(|_| "Tls::new")?);
                STARTED = Some(t);
                t
            }
        }
    };

    let mut client_cfg = ClientSessionConfig::new();
    client_cfg.ca_chain = Some(Certificate::new(X509::PEM(CA)).map_err(|_| "CA")?);
    client_cfg.server_name = Some(SERVER_NAME);
    client_cfg.min_version = TlsVersion::Tls1_3;
    client_cfg.ciphersuites = Some(&SUITES);
    client_cfg.key_exchange_groups = Some(&GROUPS);
    let mut server_cfg = ServerSessionConfig::new(Authentication::Certificate(Credentials {
        certificate: Certificate::new(X509::PEM(SERVER_CERT)).map_err(|_| "server certificate")?,
        private_key: PrivateKey::new(X509::PEM(SERVER_KEY), None).map_err(|_| "server key")?,
    }));
    server_cfg.min_version = TlsVersion::Tls1_3;

    let (c2s, s2c) = (RefCell::new(Queue::default()), RefCell::new(Queue::default()));
    let mut client = Session::new(
        tls.reference(),
        End { rx: &s2c, tx: &c2s },
        &SessionConfig::Client(client_cfg),
    )
    .map_err(|_| "client session")?;
    let mut server = Session::new(
        tls.reference(),
        End { rx: &c2s, tx: &s2c },
        &SessionConfig::Server(server_cfg),
    )
    .map_err(|_| "server session")?;
    let mut secrets = Box::new(Secrets::default());
    // SAFETY: `secrets` outlives the handshake
    unsafe {
        sys::mbedtls_ssl_set_export_keys_cb(
            client.ssl_context_ptr(),
            Some(export_keys),
            &mut *secrets as *mut Secrets as *mut c_void,
        )
    };
    let (c0, i0) = counters();
    let t0 = embassy_time::Instant::now();
    // (one side that gives up leaves the other waiting for its next message)
    let (c, s) = embassy_time::with_timeout(
        embassy_time::Duration::from_secs(60),
        embassy_futures::join::join(client.connect(), server.connect()),
    )
    .await
    .map_err(|_| "handshake: no progress in 60 s")?;
    let (c1, i1) = counters();
    // SAFETY: as above
    unsafe { sys::mbedtls_ssl_set_export_keys_cb(client.ssl_context_ptr(), None, core::ptr::null_mut()) };
    if let Err(e) = c {
        log::error!("tls: client: {e:?}");
        return Err("client handshake");
    }
    if let Err(e) = s {
        log::error!("tls: server: {e:?}");
        return Err("server handshake");
    }
    log::info!(
        "tls: handshake {:?} {:?}, certificate verified ({:#x}): both sides {} cycles, {} instructions, {} ms",
        client.tls_version(),
        client.tls_ciphersuite(),
        client.tls_verification_details(),
        c1.wrapping_sub(c0),
        i1.wrapping_sub(i0),
        t0.elapsed().as_millis()
    );
    let (Some(cs), Some(ss)) = (secrets.client, secrets.server) else {
        return Err("no traffic secrets");
    };

    // ---- server -> client: MbedTLS seals, tlsrec opens in place, in 1460-byte pieces
    let data: Vec<u8> = (0..40_000u32).map(|i| (i * 7 + i / 251) as u8).collect();
    let mut at = 0;
    while at < data.len() {
        at += server.write(&data[at..]).await.map_err(|_| "server write")?;
    }
    server.flush().await.map_err(|_| "server flush")?;
    let mut wire: Vec<u8> = s2c.borrow_mut().bytes.drain(..).collect();
    let mut reader = tlsrec::Reader::new(&ss);
    let mut got = Vec::with_capacity(data.len());
    let (c0, i0) = counters();
    for piece in wire.chunks_mut(1460) {
        let mut off = 0;
        while off < piece.len() {
            let (used, out) = reader.step(&mut piece[off..]).map_err(|_| "tlsrec: record refused")?;
            match out {
                tlsrec::Out::Data { pre, at, len } => {
                    got.extend(pre.lead.iter().chain(pre.byte.iter()));
                    got.resize(got.len() + pre.zeros, 0);
                    got.extend_from_slice(&piece[off + at..off + at + len]);
                }
                tlsrec::Out::Small(n) => got.extend_from_slice(reader.small(n)),
                tlsrec::Out::None | tlsrec::Out::Tickets(_) => {}
                tlsrec::Out::Closed => return Err("tlsrec: closed"),
            }
            off += used;
        }
    }
    let (c1, i1) = counters();
    if got != data {
        return Err("tlsrec: the plaintext differs");
    }
    log::info!(
        "tls: {} B from MbedTLS opened by tlsrec ({} B on the wire): {} cycles/kB, {} instructions/kB",
        data.len(),
        wire.len(),
        c1.wrapping_sub(c0) as u64 * 1024 / data.len() as u64,
        i1.wrapping_sub(i0) as u64 * 1024 / data.len() as u64
    );

    // ---- client -> server: tlsrec seals, MbedTLS opens
    let mut writer = tlsrec::Writer::new(&cs);
    let mut out = vec![0u8; tlsrec::MAX_CONTENT + tlsrec::OVERHEAD];
    for chunk in data.chunks(tlsrec::MAX_CONTENT) {
        let n = writer.seal(tlsrec::rx::CT_APPLICATION_DATA, chunk, &mut out);
        c2s.borrow_mut().bytes.extend(&out[..n]);
    }
    let mut back = vec![0u8; data.len()];
    let mut at = 0;
    while at < back.len() {
        at += server.read(&mut back[at..]).await.map_err(|_| "server read")?;
    }
    if back != data {
        return Err("MbedTLS: the plaintext differs");
    }
    log::info!("tls: {} B sealed by tlsrec opened by MbedTLS", data.len());
    Ok(())
}
