//! Helpers shared by the unit tests: a tiny executor entry point and a scripted connector.

use alloc::collections::VecDeque;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;

use crate::http::{Connector, Endpoint};

/// Runs a future to completion on a single-threaded runtime (timers work).
pub fn block_on<F: core::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(f)
}

type ConnScript = Vec<Vec<u8>>;

/// What the fake server sends, per connection.
#[derive(Clone, Default)]
pub struct Script {
    conns: VecDeque<ConnScript>,
    silent: bool,
}

impl Script {
    /// One connection that answers with these blobs, one per request written.
    pub fn new(responses: &[&[u8]]) -> Self {
        Self::per_connection(&[responses])
    }

    /// Several connections, each with its own blobs; further connects fail.
    pub fn per_connection(conns: &[&[&[u8]]]) -> Self {
        Self {
            conns: conns
                .iter()
                .map(|c| c.iter().map(|b| b.to_vec()).collect())
                .collect(),
            silent: false,
        }
    }

    /// Connections that swallow requests and never answer.
    pub fn silent() -> Self {
        Self {
            conns: VecDeque::new(),
            silent: true,
        }
    }
}

struct Shared {
    script: Script,
    sent: Vec<Vec<u8>>,
    hosts: Vec<alloc::string::String>,
}

/// A [`Connector`] that plays a [`Script`] and records what the client wrote.
pub struct MockConnector {
    shared: Rc<RefCell<Shared>>,
    piece: usize,
}

impl MockConnector {
    /// `piece`: the most bytes one read returns.
    pub fn new(script: Script, piece: usize) -> Self {
        Self {
            shared: Rc::new(RefCell::new(Shared {
                script,
                sent: Vec::new(),
                hosts: Vec::new(),
            })),
            piece: piece.max(1),
        }
    }

    /// `host:port` of the `index`-th connection.
    pub fn host(&self, index: usize) -> alloc::string::String {
        self.shared
            .borrow()
            .hosts
            .get(index)
            .cloned()
            .unwrap_or_default()
    }

    /// Everything written on the `index`-th connection.
    pub fn sent(&self, index: usize) -> Vec<u8> {
        self.shared
            .borrow()
            .sent
            .get(index)
            .cloned()
            .unwrap_or_default()
    }
}

pub struct MockConn {
    shared: Rc<RefCell<Shared>>,
    index: usize,
    blobs: VecDeque<Vec<u8>>,
    current: Vec<u8>,
    pos: usize,
    armed: bool,
    silent: bool,
    piece: usize,
}

#[derive(Debug)]
pub struct MockError;

impl embedded_io_async::Error for MockError {
    fn kind(&self) -> embedded_io_async::ErrorKind {
        embedded_io_async::ErrorKind::Other
    }
}

impl core::fmt::Display for MockError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("mock error")
    }
}

impl core::error::Error for MockError {}

impl embedded_io_async::ErrorType for MockConn {
    type Error = MockError;
}

impl embedded_io_async::Read for MockConn {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, MockError> {
        if self.silent {
            return core::future::pending().await;
        }
        if self.pos == self.current.len() {
            match self.blobs.front() {
                None => return Ok(0),
                Some(_) if !self.armed => return core::future::pending().await,
                // An empty blob stands for "the server never answers this request".
                Some(b) if b.is_empty() => return core::future::pending().await,
                Some(_) => {
                    self.current = self.blobs.pop_front().unwrap_or_default();
                    self.pos = 0;
                    self.armed = false;
                }
            }
        }
        let n = buf.len().min(self.piece).min(self.current.len() - self.pos);
        buf[..n].copy_from_slice(&self.current[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl embedded_io_async::Write for MockConn {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, MockError> {
        self.armed = true;
        self.shared.borrow_mut().sent[self.index].extend_from_slice(buf);
        Ok(buf.len())
    }

    async fn flush(&mut self) -> Result<(), MockError> {
        Ok(())
    }
}

impl Connector for MockConnector {
    type Conn = MockConn;
    type Error = MockError;

    async fn connect(&self, endpoint: &Endpoint<'_>) -> Result<MockConn, MockError> {
        let mut shared = self.shared.borrow_mut();
        let silent = shared.script.silent;
        let blobs = match shared.script.conns.pop_front() {
            Some(b) => b.into(),
            None if silent => VecDeque::new(),
            None => return Err(MockError),
        };
        shared.sent.push(Vec::new());
        shared
            .hosts
            .push(alloc::format!("{}:{}", endpoint.host, endpoint.port));
        let index = shared.sent.len() - 1;
        Ok(MockConn {
            shared: self.shared.clone(),
            index,
            blobs,
            current: Vec::new(),
            pos: 0,
            armed: false,
            silent,
            piece: self.piece,
        })
    }
}

/// A device that does not know the time.
pub struct NoClock;

impl crate::time::Clock for NoClock {
    fn now_unix_ms(&self) -> Option<u64> {
        None
    }
}

/// A token store with a fixed content.
pub struct FixedStore(pub Option<crate::session::StoredSession>);

impl crate::session::TokenStore for FixedStore {
    async fn load(
        &self,
    ) -> Result<Option<crate::session::StoredSession>, crate::session::StoreError> {
        Ok(self.0.clone())
    }

    async fn save(
        &self,
        _session: &crate::session::StoredSession,
    ) -> Result<(), crate::session::StoreError> {
        Ok(())
    }

    async fn clear(&self) -> Result<(), crate::session::StoreError> {
        Ok(())
    }
}

/// A fixed "random" source for tests that do not care.
pub struct NoRng;

impl crate::session::Rng for NoRng {
    fn fill(&self, buf: &mut [u8]) {
        buf.fill(0x5a);
    }
}

/// A clock that stands still at a plausible time.
pub struct FixedClock;

impl crate::time::Clock for FixedClock {
    fn now_unix_ms(&self) -> Option<u64> {
        Some(1_765_000_000_000)
    }
}
