//! Shared test plumbing: tokio streams behind the crate's `Connector`, a deterministic RNG,
//! and helpers around the in-process emulator.
#![allow(dead_code)]

use std::io;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use grokvoice::{AuthProvider, Clock, Connector, Rng, Target};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

pub const T: Duration = Duration::from_secs(10);

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// A tokio stream as an `embedded_io_async` stream, with optional fault injection.
pub struct Stream {
    io: Box<dyn Io>,
    /// The receive side can be offloaded (`RxOffload`): a task of its own reads and feeds the
    /// job, on another thread of a multi-threaded runtime — as the station's second core does.
    pub offloadable: bool,
    off: Option<Offloaded>,
    /// Reads return at most this many bytes (0: no limit).
    pub read_chunk: usize,
    /// Writes take at most this many bytes per call (0: no limit).
    pub write_chunk: usize,
    pub stats: Arc<Stats>,
}

#[derive(Default)]
pub struct Stats {
    pub bytes_read: AtomicU64,
    pub bytes_written: AtomicU64,
    pub writes: AtomicUsize,
    /// From now on nothing is taken / nothing arrives: a path that has died without a word
    /// (a link that is gone, a peer that has stopped reading).
    pub stall_writes: std::sync::atomic::AtomicBool,
    pub stall_reads: std::sync::atomic::AtomicBool,
}

impl Stream {
    pub fn new(io: impl Io + 'static) -> Self {
        Self {
            io: Box::new(io),
            offloadable: false,
            off: None,
            read_chunk: 0,
            write_chunk: 0,
            stats: Arc::default(),
        }
    }
}

#[derive(Debug)]
pub struct IoError(pub io::Error);

impl embedded_io_async::Error for IoError {
    fn kind(&self) -> embedded_io_async::ErrorKind {
        use embedded_io_async::ErrorKind as K;
        match self.0.kind() {
            io::ErrorKind::ConnectionReset => K::ConnectionReset,
            io::ErrorKind::ConnectionAborted => K::ConnectionAborted,
            io::ErrorKind::BrokenPipe => K::BrokenPipe,
            io::ErrorKind::TimedOut => K::TimedOut,
            io::ErrorKind::UnexpectedEof => K::ConnectionReset,
            _ => K::Other,
        }
    }
}

impl core::fmt::Display for IoError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for IoError {}

impl embedded_io_async::ErrorType for Stream {
    type Error = IoError;
}

impl embedded_io_async::Read for Stream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, IoError> {
        let limit = if self.read_chunk == 0 {
            buf.len()
        } else {
            buf.len().min(self.read_chunk)
        };
        if self.stats.stall_reads.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
        // tokio's `read` is cancel-safe, as the crate requires.
        let n = self.io.read(&mut buf[..limit]).await.map_err(IoError)?;
        self.stats.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

type Job = Box<dyn grokvoice::PlainRx + Send>;

/// The receive side, handed to a task of its own.
struct Offloaded {
    write: tokio::io::WriteHalf<Box<dyn Io>>,
    job: Arc<std::sync::Mutex<Option<Job>>>,
    task: tokio::task::JoinHandle<()>,
}

/// Reads and feeds the job in pieces of random size until the job is taken back.
async fn feed_task(
    mut read: tokio::io::ReadHalf<Box<dyn Io>>,
    job: Arc<std::sync::Mutex<Option<Job>>>,
    stats: Arc<Stats>,
) {
    let mut buf = vec![0u8; 4096];
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    loop {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let want = 1 + (seed % 1500) as usize;
        let n = match read.read(&mut buf[..want]).await {
            Ok(0) | Err(_) => {
                let failed = false;
                if let Some(j) = job.lock().unwrap().as_mut() {
                    j.end(failed);
                }
                return;
            }
            Ok(n) => n,
        };
        stats.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
        let mut at = 0;
        while at < n {
            let took = match job.lock().unwrap().as_mut() {
                None => return,
                Some(j) => j.feed(&mut buf[at..n]),
            };
            at += took;
            if took == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }
}

#[allow(unsafe_code)]
impl grokvoice::RxOffload for Stream {
    unsafe fn offload<J: grokvoice::PlainRx + Send>(&mut self, job: J) -> Result<(), J> {
        if !self.offloadable || self.off.is_some() {
            return Err(job);
        }
        let boxed: Box<dyn grokvoice::PlainRx + Send + '_> = Box::new(job);
        // SAFETY: the caller keeps what the job refers to alive until `take_back`, which
        // drops the job before it returns (and the task never touches it after that)
        let boxed: Job = unsafe { std::mem::transmute(boxed) };
        let io = std::mem::replace(&mut self.io, Box::new(tokio::io::duplex(1).0));
        let (read, write) = tokio::io::split(io);
        let job = Arc::new(std::sync::Mutex::new(Some(boxed)));
        let task = tokio::spawn(feed_task(read, job.clone(), self.stats.clone()));
        self.off = Some(Offloaded { write, job, task });
        Ok(())
    }

    fn take_back(&mut self) {
        if let Some(off) = &self.off {
            off.task.abort();
            let job = off.job.lock().unwrap().take();
            drop(job);
        }
    }
}

impl embedded_io_async::Write for Stream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, IoError> {
        let limit = if self.write_chunk == 0 {
            buf.len()
        } else {
            buf.len().min(self.write_chunk)
        };
        if self.stats.stall_writes.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
        let n = match &mut self.off {
            Some(off) => off.write.write(&buf[..limit]).await.map_err(IoError)?,
            None => self.io.write(&buf[..limit]).await.map_err(IoError)?,
        };
        self.stats
            .bytes_written
            .fetch_add(n as u64, Ordering::Relaxed);
        self.stats.writes.fetch_add(1, Ordering::Relaxed);
        Ok(n)
    }

    async fn flush(&mut self) -> Result<(), IoError> {
        match &mut self.off {
            Some(off) => off.write.flush().await.map_err(IoError),
            None => self.io.flush().await.map_err(IoError),
        }
    }
}

/// Opens TCP or TLS connections (trusting the emulator's CA), like the firmware's connector.
pub struct TestConnector {
    pub ca_der: Vec<u8>,
    /// Streams whose receive side can be offloaded.
    pub offloadable: bool,
    pub read_chunk: usize,
    pub write_chunk: usize,
    /// What was asked for, in order: `host:port tls alpn`.
    pub log: Vec<String>,
    pub last_stats: Arc<Stats>,
}

impl TestConnector {
    pub fn new(ca_der: &[u8]) -> Self {
        Self {
            ca_der: ca_der.to_vec(),
            offloadable: false,
            read_chunk: 0,
            write_chunk: 0,
            log: Vec::new(),
            last_stats: Arc::default(),
        }
    }
}

impl Connector for TestConnector {
    type Stream = Stream;
    type Error = String;

    async fn connect(&mut self, target: &Target<'_>) -> Result<Stream, String> {
        self.log.push(format!(
            "{}:{} tls={} alpn={:?}",
            target.host, target.port, target.tls, target.alpn
        ));
        let tcp = TcpStream::connect((target.host, target.port))
            .await
            .map_err(|e| format!("connect: {e}"))?;
        let _ = tcp.set_nodelay(true);
        let mut stream = if target.tls {
            let config = fakegrok::tls::client_config(&self.ca_der, target.alpn)?;
            let name = rustls::pki_types::ServerName::try_from(target.host.to_owned())
                .map_err(|e| e.to_string())?;
            let tls = tokio_rustls::TlsConnector::from(config)
                .connect(name, tcp)
                .await
                .map_err(|e| format!("TLS: {e}"))?;
            if !target.alpn.is_empty() {
                let got = tls
                    .get_ref()
                    .1
                    .alpn_protocol()
                    .map(|p| String::from_utf8_lossy(p).into_owned());
                if got.as_deref() != Some(target.alpn[0]) {
                    return Err(format!("ALPN: wanted {:?}, got {got:?}", target.alpn));
                }
            }
            Stream::new(tls)
        } else {
            Stream::new(tcp)
        };
        stream.read_chunk = self.read_chunk;
        stream.offloadable = self.offloadable;
        stream.write_chunk = self.write_chunk;
        self.last_stats = stream.stats.clone();
        Ok(stream)
    }
}

/// xorshift: deterministic "random" bytes for masks and fuzzing.
#[derive(Clone)]
pub struct TestRng(pub u64);

impl TestRng {
    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n.max(1) as u64) as usize
    }
}

impl Rng for TestRng {
    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf {
            *b = self.next_u64() as u8;
        }
    }
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn unix_millis(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

/// Header set of a user RPC, taken from the emulator's simulated device after its login.
pub struct SimAuth<'a>(pub &'a fakegrok::sim::SimDevice);

impl AuthProvider for SimAuth<'_> {
    fn request_headers(&mut self, emit: &mut dyn FnMut(&str, &str)) {
        for (name, value) in self.0.headers(fakegrok::sim::Profile::User, false) {
            emit(&name, &value);
        }
    }
}

pub async fn start_fake() -> fakegrok::Fake {
    fakegrok::Fake::start(fakegrok::Options::for_tests())
        .await
        .expect("emulator starts")
}

pub async fn start_fake_with(patch: serde_json::Value) -> fakegrok::Fake {
    let mut opts = fakegrok::Options::for_tests();
    opts.config = opts.config.patched(&patch).expect("valid config patch");
    fakegrok::Fake::start(opts).await.expect("emulator starts")
}

/// A logged-in simulated device (source of valid request headers).
pub async fn logged_in(fake: &fakegrok::Fake) -> fakegrok::sim::SimDevice {
    let urls = fake.urls();
    let mut d = fakegrok::sim::SimDevice::new(&urls.api, &urls.website, Some(fake.ca_der()))
        .expect("device");
    let pending = d.start_login().await.expect("login intent");
    assert!(fake.approve_code(&pending.short_code));
    assert_eq!(
        d.poll_login(&pending).await.expect("poll"),
        fakegrok::sim::PollResult::Done
    );
    d
}

pub fn assert_clean(fake: &fakegrok::Fake) {
    let v = fake.violations();
    assert!(v.is_empty(), "unexpected protocol violations: {v:#?}");
}

pub fn samples_to_bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

pub fn bytes_to_samples(bytes: &[u8]) -> Vec<i16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect()
}

/// Speech-like test signal: a pulse train through three formant resonators, with a syllable
/// envelope. Deterministic.
pub fn speech_like(rate: u32, ms: u32, seed: u64) -> Vec<i16> {
    let n = (rate as u64 * ms as u64 / 1000) as usize;
    let mut rng = TestRng(seed | 1);
    let mut out = Vec::with_capacity(n);
    let formants = [(700.0f64, 80.0f64), (1220.0, 90.0), (2600.0, 120.0)];
    let mut state = [[0.0f64; 2]; 3];
    let mut phase = 0.0f64;
    let dt = 1.0 / rate as f64;
    for i in 0..n {
        let t = i as f64 * dt;
        // Pitch wanders around 120 Hz; syllables at about 4 Hz.
        let pitch = 120.0 + 25.0 * (t * 2.1).sin() + 10.0 * (t * 5.3).sin();
        phase += pitch * dt;
        let mut excitation = 0.0;
        if phase >= 1.0 {
            phase -= 1.0;
            excitation = 1.0;
        }
        excitation += ((rng.next_u64() >> 40) as f64 / (1u64 << 24) as f64 - 0.5) * 0.02;
        let envelope = (0.55 + 0.45 * (t * 4.0 * std::f64::consts::TAU).sin()).max(0.0);
        let mut sample = 0.0;
        for (k, (freq, bw)) in formants.iter().enumerate() {
            let r = (-std::f64::consts::PI * bw * dt).exp();
            let c = 2.0 * r * (std::f64::consts::TAU * freq * dt).cos();
            let y = excitation + c * state[k][0] - r * r * state[k][1];
            state[k][1] = state[k][0];
            state[k][0] = y;
            sample += y / (k + 1) as f64;
        }
        out.push((sample * envelope * 2500.0).clamp(-30000.0, 30000.0) as i16);
    }
    // Fade the edges.
    let fade = (rate / 100) as usize;
    for i in 0..fade.min(n / 2) {
        let g = i as f64 / fade as f64;
        out[i] = (out[i] as f64 * g) as i16;
        out[n - 1 - i] = (out[n - 1 - i] as f64 * g) as i16;
    }
    out
}

/// Normalised cross-correlation of two signals at the best lag within `max_lag` samples.
pub fn correlation(a: &[i16], b: &[i16], max_lag: usize) -> (f64, isize) {
    let mut best = (f64::MIN, 0isize);
    for lag in -(max_lag as isize)..=(max_lag as isize) {
        let (mut ab, mut aa, mut bb) = (0.0f64, 0.0f64, 0.0f64);
        for (i, &x) in a.iter().enumerate() {
            let j = i as isize + lag;
            if j < 0 || j as usize >= b.len() {
                continue;
            }
            let (x, y) = (x as f64, b[j as usize] as f64);
            ab += x * y;
            aa += x * x;
            bb += y * y;
        }
        let c = if aa > 0.0 && bb > 0.0 {
            ab / (aa.sqrt() * bb.sqrt())
        } else {
            0.0
        };
        if c > best.0 {
            best = (c, lag);
        }
    }
    best
}

pub fn rms(samples: &[i16]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples
        .iter()
        .map(|&s| (s as f64) * (s as f64))
        .sum::<f64>()
        / samples.len() as f64)
        .sqrt()
}
