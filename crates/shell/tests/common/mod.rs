//! Shared helpers for the shell integration tests.
#![allow(dead_code)]

use std::rc::Rc;

use shell::{
    ExecOutcome, ExecRequest, ExecResult, OutputSink, README_ROM_FILE, Session, SessionConfig,
    ShellEnv,
};
use vfs::devfs::mock::MockNodes;
use vfs::setup::{standard_tree, TreeConfig};
use vfs::{async_trait, Clock, DevConfig, MemFs, RomFile, Vfs};

/// 2026-12-09 01:22:33 UTC.
pub const NOW: u64 = 1_796_779_353;

pub struct FixedClock;
impl Clock for FixedClock {
    fn unix_time(&self) -> u64 {
        NOW
    }
}

#[derive(Default)]
pub struct Capture {
    pub out: Vec<u8>,
    pub err: Vec<u8>,
    /// Interleaved record of chunks: (is_stderr, bytes).
    pub chunks: Vec<(bool, Vec<u8>)>,
}

#[async_trait(?Send)]
impl OutputSink for Capture {
    async fn stdout(&mut self, data: &[u8]) {
        self.out.extend_from_slice(data);
        self.chunks.push((false, data.to_vec()));
    }
    async fn stderr(&mut self, data: &[u8]) {
        self.err.extend_from_slice(data);
        self.chunks.push((true, data.to_vec()));
    }
}

pub struct TestEnv;

#[async_trait(?Send)]
impl ShellEnv for TestEnv {
    fn unix_time(&self) -> u64 {
        NOW
    }
}

pub static ROM: [RomFile; 2] = [
    README_ROM_FILE,
    RomFile {
        path: "/API.md",
        data: b"# App API\n(placeholder for tests)\n",
    },
];

/// A VFS with a RAM root (standing in for flash), the ROM overlay, `/tmp`,
/// `/dev` and `/proc` (mock device).
pub fn tree(root_bytes: usize) -> (Rc<Vfs>, Rc<MockNodes>) {
    let nodes = Rc::new(MockNodes::new());
    let vfs = block_on(standard_tree(TreeConfig {
        root: Rc::new(MemFs::with_clock(root_bytes, Rc::new(FixedClock))),
        rom: &ROM,
        tmp_bytes: 256 * 1024,
        nodes: Some(nodes.clone()),
        dev: DevConfig::DEFAULT,
        clock: Rc::new(FixedClock),
    }))
    .expect("tree");
    (vfs, nodes)
}

pub fn session() -> Session {
    let (vfs, _) = tree(4 << 20);
    Session::new(vfs, Rc::new(TestEnv), SessionConfig::default())
}

pub fn block_on<F: std::future::Future>(f: F) -> F::Output {
    futures_executor::block_on(f)
}

pub struct Run {
    pub out: String,
    pub err: String,
    pub code: i32,
    pub result: ExecResult,
}

pub fn exec(sess: &Session, req: ExecRequest<'_>) -> Run {
    let mut cap = Capture::default();
    let result = block_on(sess.exec(req, &mut cap));
    let code = match &result.outcome {
        ExecOutcome::Exited(c) => *c,
        ExecOutcome::Aborted(_) => -1,
        ExecOutcome::Backgrounded(_) => -2,
    };
    Run {
        out: String::from_utf8_lossy(&cap.out).into_owned(),
        err: String::from_utf8_lossy(&cap.err).into_owned(),
        code,
        result,
    }
}

/// Run a command line and return stdout, stderr and the exit status.
pub fn run(sess: &Session, command: &str) -> Run {
    exec(
        sess,
        ExecRequest {
            command,
            ..Default::default()
        },
    )
}

/// Run and expect success; returns stdout.
pub fn ok(sess: &Session, command: &str) -> String {
    let r = run(sess, command);
    assert_eq!(r.code, 0, "{command:?} failed: {}{}", r.out, r.err);
    r.out
}

// ---- a recording ShellEnv -------------------------------------------------

use shell::{ByteSink, ByteSource, EnvError, EnvResult, HttpRequest, HttpSink, SourceLang};
use std::cell::RefCell;

/// A `ShellEnv` that records what it was asked to do and answers from
/// canned data.
#[derive(Default)]
pub struct MockEnv {
    pub calls: RefCell<Vec<String>>,
    /// Bodies received by `http` (request bodies) in order.
    pub bodies: RefCell<Vec<Vec<u8>>>,
    pub home: RefCell<String>,
}

impl MockEnv {
    pub fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.borrow_mut())
    }
}

#[async_trait(?Send)]
impl ShellEnv for MockEnv {
    fn unix_time(&self) -> u64 {
        NOW
    }
    fn hostname(&self) -> String {
        "core2".into()
    }
    fn machine(&self) -> String {
        "esp32s3".into()
    }
    fn board(&self) -> String {
        "epaper-1in54-v2".into()
    }
    async fn tone(&self, hz: u32, ms: u32) -> EnvResult<()> {
        self.calls.borrow_mut().push(format!("tone {hz} {ms}"));
        Ok(())
    }
    async fn say(&self, text: &str) -> EnvResult<()> {
        self.calls.borrow_mut().push(format!("say {text}"));
        Ok(())
    }
    async fn vibrate(&self, ms: u32) -> EnvResult<()> {
        self.calls.borrow_mut().push(format!("vibrate {ms}"));
        Ok(())
    }
    async fn notify(&self, text: &str) -> EnvResult<()> {
        self.calls.borrow_mut().push(format!("notify {text}"));
        Ok(())
    }
    async fn wifi_scan(&self, out: &mut dyn ByteSink) -> EnvResult<()> {
        out.write_all(b"HomeNet  -52  6  WPA2\nCafe  -80  11  open\n")
            .await
            .map_err(|e| EnvError(e.to_string()))
    }
    async fn http(
        &self,
        req: &HttpRequest<'_>,
        body: &mut dyn ByteSource,
        sink: &mut dyn HttpSink,
    ) -> EnvResult<()> {
        let mut data = Vec::new();
        if req.body_len.is_some() {
            let mut buf = [0u8; 64];
            loop {
                let n = body
                    .read(&mut buf)
                    .await
                    .map_err(|e| EnvError(e.to_string()))?;
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
            }
        }
        let hdrs: Vec<String> = req
            .headers
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        self.calls.borrow_mut().push(format!(
            "http {} {} len={:?} follow={} [{}]",
            req.method,
            req.url,
            req.body_len,
            req.follow_redirects,
            hdrs.join(",")
        ));
        self.bodies.borrow_mut().push(data.clone());
        if req.url.contains("unreachable") {
            return Err(EnvError::new("Could not resolve host"));
        }
        let (status, text): (u16, Vec<u8>) = if req.url.contains("/missing") {
            (404, b"not found\n".to_vec())
        } else if req.url.contains("/echo") {
            (200, data)
        } else if req.url.contains("/big") {
            (200, vec![b'x'; 100_000])
        } else {
            (200, b"{\"ok\":true,\"temp\":21.5}\n".to_vec())
        };
        let e = |e: shell::IoError| EnvError(e.to_string());
        sink.head(
            status,
            &[("Content-Type".to_string(), "application/json".to_string())],
        )
        .await
        .map_err(e)?;
        for chunk in text.chunks(1000) {
            sink.body(chunk).await.map_err(e)?;
        }
        Ok(())
    }
    async fn build(
        &self,
        name: &str,
        lang: SourceLang,
        src: &mut dyn ByteSource,
        wasm: &mut dyn ByteSink,
        log: &mut dyn ByteSink,
    ) -> EnvResult<bool> {
        let mut source = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            let n = src
                .read(&mut buf)
                .await
                .map_err(|e| EnvError(e.to_string()))?;
            if n == 0 {
                break;
            }
            source.extend_from_slice(&buf[..n]);
        }
        self.calls
            .borrow_mut()
            .push(format!("build {name} {lang:?} {}", source.len()));
        if source.windows(5).any(|w| w == b"ERROR") {
            let _ = log.write_all(b"error: expected `;`\n --> line 1\n").await;
            return Ok(false);
        }
        let e = |e: shell::IoError| EnvError(e.to_string());
        wasm.write_all(b"\0asm\x01\0\0\0").await.map_err(e)?;
        wasm.write_all(&source).await.map_err(e)?;
        Ok(true)
    }
    async fn app_run(
        &self,
        path: &str,
        args: &[String],
        stdout: &mut dyn ByteSink,
    ) -> EnvResult<i32> {
        self.calls
            .borrow_mut()
            .push(format!("run {path} {}", args.join(" ")));
        if args.first().map(|s| s.as_str()) == Some("forever") {
            loop {
                embassy_time::Timer::after(embassy_time::Duration::from_millis(5)).await;
                let _ = stdout.write_all(b"tick\n").await;
            }
        }
        let _ = stdout.write_all(b"app output\n").await;
        Ok(args.len() as i32)
    }
    async fn app_stop(&self, name: &str) -> EnvResult<()> {
        self.calls.borrow_mut().push(format!("stop {name}"));
        if name == "ghost" {
            return Err(EnvError::new("ghost: not running"));
        }
        Ok(())
    }
    async fn home_set(&self, path: &str) -> EnvResult<()> {
        *self.home.borrow_mut() = path.to_string();
        Ok(())
    }
    async fn home_get(&self) -> EnvResult<String> {
        Ok(self.home.borrow().clone())
    }
    async fn reboot(&self) -> EnvResult<()> {
        self.calls.borrow_mut().push("reboot".into());
        Ok(())
    }
}

/// A full station on RAM: returns the session, the device mock, the env
/// mock and the root filesystem (for handle-leak checks).
pub struct Station {
    pub s: Session,
    pub nodes: Rc<MockNodes>,
    pub env: Rc<MockEnv>,
    pub root: Rc<MemFs>,
    pub vfs: Rc<Vfs>,
}

pub fn station() -> Station {
    station_with(SessionConfig::default())
}

pub fn station_with(cfg: SessionConfig) -> Station {
    let nodes = Rc::new(MockNodes::new());
    let root = Rc::new(MemFs::with_clock(4 << 20, Rc::new(FixedClock)));
    let vfs = block_on(standard_tree(TreeConfig {
        root: root.clone(),
        rom: &ROM,
        tmp_bytes: 512 * 1024,
        nodes: Some(nodes.clone()),
        dev: DevConfig::DEFAULT,
        clock: Rc::new(FixedClock),
    }))
    .expect("tree");
    let env = Rc::new(MockEnv::default());
    let s = Session::new(vfs.clone(), env.clone(), cfg);
    Station {
        s,
        nodes,
        env,
        root,
        vfs,
    }
}
