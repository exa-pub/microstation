//! Shared test rig: an in-process fakegrok, a tokio (+ rustls) `Connector`, in-memory stores.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::io::Read as _;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use embedded_io_adapters::tokio_1::FromTokio;
use fakegrok::{Fake, Options};
use grokclient::http::{Connector, Endpoint};
use grokclient::session::{ClientConfig, Rng, Session, StoreError, StoredSession, TokenStore};
use grokclient::time::Clock;
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

/// Generous timeout for things that should happen at once.
pub const T: Duration = Duration::from_secs(15);

/// A stream to the emulator: plain TCP or TLS.
pub enum Stream {
    Plain(FromTokio<TcpStream>),
    Tls(Box<FromTokio<TlsStream<TcpStream>>>),
}

impl embedded_io_async::ErrorType for Stream {
    type Error = std::io::Error;
}

impl embedded_io_async::Read for Stream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        match self {
            Stream::Plain(s) => s.read(buf).await,
            Stream::Tls(s) => s.read(buf).await,
        }
    }
}

impl embedded_io_async::Write for Stream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        match self {
            Stream::Plain(s) => s.write(buf).await,
            Stream::Tls(s) => s.write(buf).await,
        }
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        match self {
            Stream::Plain(s) => s.flush().await,
            Stream::Tls(s) => s.flush().await,
        }
    }
}

/// Opens TCP (and TLS, trusting the emulator's CA) connections with tokio.
pub struct TokioConnector {
    tls: Option<tokio_rustls::TlsConnector>,
    /// Connections opened so far.
    pub connects: Cell<u32>,
    /// Roles of the connections opened, in order.
    pub roles: RefCell<Vec<grokclient::http::ConnRole>>,
    /// While set, connecting fails (network down).
    pub offline: Cell<bool>,
}

impl TokioConnector {
    pub fn new(ca_der: Option<&[u8]>) -> Self {
        let tls = ca_der.filter(|c| !c.is_empty()).map(|der| {
            let mut roots = rustls::RootCertStore::empty();
            roots
                .add(rustls::pki_types::CertificateDer::from(der.to_vec()))
                .expect("CA");
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
            tokio_rustls::TlsConnector::from(Arc::new(config))
        });
        Self {
            tls,
            connects: Cell::new(0),
            roles: RefCell::new(Vec::new()),
            offline: Cell::new(false),
        }
    }
}

impl Connector for TokioConnector {
    type Conn = Stream;
    type Error = std::io::Error;

    async fn connect(&self, endpoint: &Endpoint<'_>) -> Result<Stream, std::io::Error> {
        if self.offline.get() {
            return Err(std::io::Error::other("offline"));
        }
        self.connects.set(self.connects.get() + 1);
        self.roles.borrow_mut().push(endpoint.role);
        let tcp = TcpStream::connect((endpoint.host, endpoint.port)).await?;
        tcp.set_nodelay(true)?;
        if !endpoint.tls {
            return Ok(Stream::Plain(FromTokio::new(tcp)));
        }
        let connector = self
            .tls
            .as_ref()
            .ok_or_else(|| std::io::Error::other("no CA configured"))?;
        let name = rustls::pki_types::ServerName::try_from(endpoint.host.to_owned())
            .map_err(std::io::Error::other)?;
        let tls = connector.connect(name, tcp).await?;
        Ok(Stream::Tls(Box::new(FromTokio::new(tls))))
    }
}

/// The host's clock, optionally wrong by an offset, or absent.
pub struct TestClock {
    pub known: Cell<bool>,
    pub offset_ms: Cell<i64>,
    /// Last server time reported through `Clock::server_time`.
    pub server_time: Cell<u64>,
}

impl TestClock {
    pub fn system() -> Self {
        Self {
            known: Cell::new(true),
            offset_ms: Cell::new(0),
            server_time: Cell::new(0),
        }
    }

    pub fn unknown() -> Self {
        Self {
            known: Cell::new(false),
            offset_ms: Cell::new(0),
            server_time: Cell::new(0),
        }
    }
}

pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_millis() as u64
}

impl Clock for TestClock {
    fn now_unix_ms(&self) -> Option<u64> {
        self.known
            .get()
            .then(|| (unix_ms() as i64 + self.offset_ms.get()) as u64)
    }

    fn server_time(&self, unix_ms: u64) {
        self.server_time.set(unix_ms);
    }
}

/// `/dev/urandom`.
pub struct OsRng;

impl Rng for OsRng {
    fn fill(&self, buf: &mut [u8]) {
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(buf))
            .expect("urandom");
    }
}

/// An in-memory token store that counts and can "lose power" right after a write.
#[derive(Default)]
pub struct MemStore {
    pub record: RefCell<Option<StoredSession>>,
    pub saves: Cell<u32>,
    pub clears: Cell<u32>,
    /// When set, the save with this number (1-based) stores the record and then never returns.
    pub hang_after_save: Cell<u32>,
    pub hung: tokio::sync::Notify,
    pub fail: Cell<bool>,
}

impl TokenStore for MemStore {
    async fn load(&self) -> Result<Option<StoredSession>, StoreError> {
        Ok(self.record.borrow().clone())
    }

    async fn save(&self, session: &StoredSession) -> Result<(), StoreError> {
        if self.fail.get() {
            return Err(StoreError);
        }
        *self.record.borrow_mut() = Some(session.clone());
        self.saves.set(self.saves.get() + 1);
        if self.hang_after_save.get() == self.saves.get() {
            self.hung.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    async fn clear(&self) -> Result<(), StoreError> {
        *self.record.borrow_mut() = None;
        self.clears.set(self.clears.get() + 1);
        Ok(())
    }
}

/// Everything a `Session` borrows.
pub struct Rig {
    pub fake: Fake,
    pub connector: TokioConnector,
    pub clock: TestClock,
    pub rng: OsRng,
    pub store: MemStore,
    pub machine_id: String,
    pub tls: bool,
}

pub type TestSession<'a> = Session<'a, TokioConnector, MemStore>;

impl Rig {
    /// A strict emulator (header profiles and checksum time bucket enforced) with extra
    /// configuration, reached over TLS.
    pub async fn start(patch: Value) -> Rig {
        Self::start_with(patch, true).await
    }

    /// As [`Rig::start`], over plain HTTP (for the memory tests: no TLS library in the picture).
    pub async fn start_plain(patch: Value) -> Rig {
        Self::start_with(patch, false).await
    }

    async fn start_with(patch: Value, tls: bool) -> Rig {
        init_log();
        let mut opts = Options::for_tests();
        let mut config = json!({"strict_headers": true, "checksum": "strict"});
        for (k, v) in patch.as_object().cloned().unwrap_or_default() {
            config[k] = v;
        }
        opts.config = opts.config.patched(&config).expect("valid config patch");
        let fake = Fake::start(opts).await.expect("emulator starts");
        let connector = TokioConnector::new(tls.then(|| fake.ca_der()));
        Rig {
            fake,
            connector,
            clock: TestClock::system(),
            rng: OsRng,
            store: MemStore::default(),
            machine_id: grokclient::session::uuid_v4(&OsRng),
            tls,
        }
    }

    pub fn config(&self) -> ClientConfig {
        let urls = self.fake.urls();
        ClientConfig {
            api_base: if self.tls { urls.api } else { urls.api_plain },
            website_base: if self.tls {
                urls.website
            } else {
                urls.website_plain
            },
            ..ClientConfig::default()
        }
    }

    pub fn session(&self) -> TestSession<'_> {
        self.session_with(self.config())
    }

    pub fn session_with(&self, cfg: ClientConfig) -> TestSession<'_> {
        Session::new(
            &self.connector,
            &self.clock,
            &self.rng,
            &self.store,
            &self.machine_id,
            cfg,
        )
        .expect("session")
    }

    /// Runs the DPoP login to completion.
    pub async fn login(&self, session: &TestSession<'_>) {
        let mut login = session.begin_login().await.expect("login intent");
        let code = login.short_code.clone().expect("short code");
        assert!(
            self.fake.approve_code(&code),
            "pending login is approved by its code"
        );
        session
            .wait_login(&mut login)
            .await
            .expect("login completes");
    }

    /// A signed-in session.
    pub async fn signed_in(&self) -> TestSession<'_> {
        let session = self.session();
        self.login(&session).await;
        session
    }

    /// Fails the test if the client broke any protocol rule.
    pub fn assert_clean(&self) {
        let v = self.fake.violations();
        assert!(v.is_empty(), "unexpected protocol violations: {v:#?}");
    }

    pub fn rules(&self) -> Vec<String> {
        self.fake.violations().into_iter().map(|v| v.rule).collect()
    }
}

/// Runs `script` while `background` is being polled; the result of `script` is returned. The
/// background future (a broker's `run`, a session's `maintain`) must not finish first.
pub async fn with_background<B, S>(background: B, script: S) -> S::Output
where
    B: std::future::Future,
    S: std::future::Future,
{
    tokio::pin!(background);
    tokio::pin!(script);
    tokio::select! {
        _ = &mut background => panic!("the background task ended before the test script"),
        out = &mut script => out,
    }
}

/// Polls `check` until it returns a value or the timeout expires.
pub async fn eventually<V>(
    what: &str,
    timeout: Duration,
    mut check: impl FnMut() -> Option<V>,
) -> V {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(v) = check() {
            return v;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub mod station;

use grokclient::computer::{Broker, BrokerConfig, Permission, Timing};
use station::{EventLog, MemMachines, MemStation, ScriptPrompt};

/// What a broker borrows besides the session.
#[derive(Default)]
pub struct Parts {
    pub station: MemStation,
    pub prompt: ScriptPrompt,
    pub machines: MemMachines,
    pub events: EventLog,
}

pub type TestBroker<'a> =
    Broker<'a, TokioConnector, MemStore, MemMachines, MemStation, ScriptPrompt>;

/// The protocol's timing, scaled down so that tests of timeouts and backoffs take a moment.
pub fn fast_timing() -> Timing {
    let ms = embassy_time::Duration::from_millis;
    Timing {
        watch_connect: ms(3000),
        watch_silence: ms(1200),
        watch_backoff: (ms(40), ms(300)),
        silent_backoff: (ms(40), ms(200)),
        channel_retry: ms(150),
        poll_deadline: ms(3000),
        poll_long_deadline: ms(6000),
        safety_poll: ms(2000),
        poll_backoff: (ms(40), ms(300)),
        submit_deadline: ms(5000),
        submit_retry: ms(40),
        closing_retry: (ms(40), ms(200)),
        closing_budgets: [ms(3000); 4],
        batch_delay: ms(10),
        exec_heartbeat: ms(300),
        keepalive_tick: ms(100),
        keepalive_first: ms(200),
        keepalive_interval: ms(600),
        keepalive_deadline: ms(2000),
        keepalive_pause: ms(300),
        issue_backoff: (ms(80), ms(400)),
        cancel_grace: ms(300),
        ..Timing::default()
    }
}

pub fn broker_config() -> BrokerConfig {
    BrokerConfig {
        label: "MicroStation (no bash: run `help`)".into(),
        local_root: station::ROOT.into(),
        permission: Permission::Always,
        timing: fast_timing(),
        ..BrokerConfig::default()
    }
}

/// Emulator settings that go with [`fast_timing`].
pub fn fast_fake() -> Value {
    json!({"heartbeat_interval_ms": 200})
}

impl Rig {
    pub fn broker<'a>(
        &'a self,
        session: &'a TestSession<'a>,
        parts: &'a Parts,
        cfg: BrokerConfig,
    ) -> TestBroker<'a> {
        Broker::new(
            session,
            &parts.machines,
            &parts.station,
            &parts.prompt,
            &parts.events,
            cfg,
        )
    }

    /// Waits until the computer is online and returns its machine id.
    pub async fn online(&self) -> String {
        let id = self
            .fake
            .wait_online("first", T)
            .await
            .expect("computer comes online");
        assert_eq!(id, self.machine_id);
        id
    }

    /// Queues a request and waits for its answer.
    pub async fn ask(
        &self,
        spec: fakegrok::computer::EnqueueSpec,
    ) -> fakegrok::computer::RequestRecord {
        let id = self.fake.enqueue("first", spec).expect("queued");
        self.fake.wait_request(&id, T).await.unwrap_or_else(|| {
            panic!(
                "request {id} was not answered: {:#?}",
                self.fake.request(&id)
            )
        })
    }
}

struct StderrLog;

impl log::Log for StderrLog {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        eprintln!("[{}] {}", record.level(), record.args());
    }
    fn flush(&self) {}
}

/// Prints the client's log to stderr when `GROK_TEST_LOG` is set.
pub fn init_log() {
    if std::env::var_os("GROK_TEST_LOG").is_some() {
        let _ = log::set_logger(&StderrLog);
        log::set_max_level(log::LevelFilter::Debug);
    }
}
