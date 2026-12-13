//! Shared state of the emulator: configuration, the per-area states, the request log, recorded
//! protocol violations and injected faults.
//!
//! Locking rule: `Inner::st` is a std mutex and is never held across an `.await`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};

use crate::auth::AuthState;
use crate::chats::{ChatEvent, ChatState};
use crate::computer::ComputerState;
use crate::config::Config;
use crate::speech::SpeechState;
use crate::voice::VoiceState;

/// Base URLs the firmware has to be configured with, and where to get the CA.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Urls {
    /// Replaces `https://api2.cursor.sh` (TLS listener).
    pub api: String,
    /// Replaces `https://cursor.com` (the login page the phone opens).
    pub website: String,
    /// Replaces `wss://api.x.ai` (realtime voice).
    pub xai_ws: String,
    /// Plain-HTTP variants for early bring-up; empty if the plain listener is off.
    pub api_plain: String,
    pub website_plain: String,
    pub xai_ws_plain: String,
    /// The control API.
    pub control: String,
    /// CA certificate files (PEM, DER) in the state directory.
    pub ca_pem: String,
    pub ca_der: String,
}

/// One HTTP request as the emulator saw it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub id: u64,
    pub time_ms: i64,
    /// Listener name: `tls`, `plain`, `web-tls`, `xai-tls`, ...
    pub listener: String,
    pub tls: bool,
    pub peer: String,
    pub http_version: String,
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub request_bytes: u64,
    /// Short rendering of the decoded request, if the handler decoded one.
    pub request: String,
    /// HTTP status; 0 while the handler runs, 101 for WebSocket upgrades.
    pub status: u16,
    /// Connect code of an error answer.
    pub code: String,
    pub response_bytes: u64,
    pub duration_ms: u64,
    /// Fault rule applied, stream end reason and similar remarks.
    pub note: String,
}

/// A request that broke a rule of the protocol but was (in lenient mode) served anyway.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Violation {
    pub id: u64,
    pub time_ms: i64,
    /// Id of the request in the log, 0 if not tied to one.
    pub request: u64,
    pub path: String,
    /// Stable rule name, e.g. `profile-a/authorization-present`.
    pub rule: String,
    pub detail: String,
}

/// What an injected fault does to a matching request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum FaultAction {
    /// Only the delay.
    Pass,
    /// Answer with a Connect error instead of running the handler.
    Connect {
        code: String,
        #[serde(default)]
        message: String,
        /// `ErrorDetails.error` number to attach (30 = outdated client, 46..49 = GitHub).
        #[serde(default)]
        error_details: Option<i32>,
        /// Attach the `GrokBotUserComputerRemovedDetail` detail.
        #[serde(default)]
        removed_detail: bool,
        /// Extra response headers, e.g. `{"retry-after": "30"}`.
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
    /// Answer with a bare HTTP response (a load balancer's 502, an auth REST error).
    Http {
        status: u16,
        #[serde(default)]
        body: String,
        #[serde(default)]
        content_type: Option<String>,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
    /// Close the connection without answering.
    Close,
    /// Run the handler, then cut the connection after this many body bytes.
    Truncate { after_bytes: u64 },
}

/// A fault applied to requests whose path matches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaultRule {
    #[serde(default)]
    pub id: u64,
    /// Substring of the request path (`PollGrokBotUserComputerRequests`, `/auth/poll`), `*` for
    /// every request, `rpc:user` for bearer-authenticated RPCs, `rpc:computer` for the
    /// credential-authenticated channel.
    pub target: String,
    /// How many matching requests it applies to; absent = until removed.
    #[serde(default)]
    pub times: Option<u32>,
    /// Matching requests to let through first.
    #[serde(default)]
    pub skip: u32,
    /// Pause before the action.
    #[serde(default)]
    pub delay_ms: u64,
    #[serde(flatten)]
    pub action: FaultAction,
}

/// Transport-level faults, read on every write of every connection.
#[derive(Debug, Default)]
pub struct NetFaults {
    /// Largest plaintext write handed to TLS (or to the socket on the plain listener) at once;
    /// each becomes its own TLS record. 0 = unlimited.
    pub write_chunk: AtomicUsize,
    /// Largest write handed to the TCP socket at once (splits TLS records). 0 = unlimited.
    pub tcp_chunk: AtomicUsize,
    /// Pause after each limited write, in milliseconds.
    pub chunk_delay_ms: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct NetFaultsConfig {
    #[serde(default)]
    pub write_chunk: usize,
    #[serde(default)]
    pub tcp_chunk: usize,
    #[serde(default)]
    pub chunk_delay_ms: u64,
}

impl NetFaults {
    pub fn get(&self) -> NetFaultsConfig {
        NetFaultsConfig {
            write_chunk: self.write_chunk.load(Ordering::Relaxed),
            tcp_chunk: self.tcp_chunk.load(Ordering::Relaxed),
            chunk_delay_ms: self.chunk_delay_ms.load(Ordering::Relaxed),
        }
    }

    pub fn set(&self, c: NetFaultsConfig) {
        self.write_chunk.store(c.write_chunk, Ordering::Relaxed);
        self.tcp_chunk.store(c.tcp_chunk, Ordering::Relaxed);
        self.chunk_delay_ms.store(c.chunk_delay_ms, Ordering::Relaxed);
    }
}

const LOG_CAPACITY: usize = 5000;

#[derive(Default)]
pub struct State {
    next_id: u64,
    pub log: VecDeque<LogEntry>,
    pub violations: Vec<Violation>,
    pub faults: Vec<FaultRule>,
    /// Failed TLS handshakes (time, peer and reason): a client with the wrong suites or CA.
    pub tls_failures: Vec<(i64, String)>,
    pub auth: AuthState,
    pub computer: ComputerState,
    pub chats: ChatState,
    pub skills: crate::skills::SkillsState,
    pub speech: SpeechState,
    pub voice: VoiceState,
}

impl State {
    /// A process-wide increasing id (log entries, violations, queue items, ...).
    pub fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    pub fn log_mut(&mut self, id: u64) -> Option<&mut LogEntry> {
        // Entries are appended in id order; recent ones are near the back.
        self.log.iter_mut().rev().find(|e| e.id == id)
    }

    pub fn push_log(&mut self, entry: LogEntry) {
        if self.log.len() >= LOG_CAPACITY {
            self.log.pop_front();
        }
        self.log.push_back(entry);
    }
}

pub struct Inner {
    pub cfg: RwLock<Config>,
    pub st: Mutex<State>,
    /// Bumped whenever something a waiter may care about changed.
    pub version: watch::Sender<u64>,
    pub chat_events: broadcast::Sender<ChatEvent>,
    pub net: NetFaults,
    pub urls: RwLock<Urls>,
    /// HMAC key of the fake access tokens.
    pub secret: [u8; 32],
    pub verbose: bool,
}

impl Inner {
    pub fn new(cfg: Config, verbose: bool) -> Self {
        let (version, _) = watch::channel(0);
        let (chat_events, _) = broadcast::channel(1024);
        let st = State { chats: ChatState::with_fixtures(), ..State::default() };
        Self {
            cfg: RwLock::new(cfg),
            st: Mutex::new(st),
            version,
            chat_events,
            net: NetFaults::default(),
            urls: RwLock::new(Urls::default()),
            secret: rand::random(),
            verbose,
        }
    }

    pub fn cfg(&self) -> Config {
        self.cfg.read().expect("config lock").clone()
    }

    pub fn st(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn urls(&self) -> Urls {
        self.urls.read().expect("urls lock").clone()
    }

    /// Wakes everything waiting on [`Inner::wait_for`].
    pub fn bump(&self) {
        self.version.send_modify(|v| *v += 1);
    }

    /// The server clock in Unix milliseconds (host clock plus `clock_offset_secs`).
    pub fn now_ms(&self) -> i64 {
        let offset = self.cfg.read().expect("config lock").clock_offset_secs;
        host_now_ms() + offset * 1000
    }

    pub fn now_secs(&self) -> i64 {
        self.now_ms().div_euclid(1000)
    }

    /// The server clock as a `SystemTime` (for the `Date` header).
    pub fn now_system(&self) -> SystemTime {
        let ms = self.now_ms();
        UNIX_EPOCH + Duration::from_millis(ms.max(0) as u64)
    }

    /// Records a protocol violation.
    pub fn violation(&self, request: u64, path: &str, rule: &str, detail: impl Into<String>) {
        let detail = detail.into();
        if self.verbose {
            eprintln!("fakegrok: VIOLATION {rule} on {path}: {detail}");
        }
        let time_ms = self.now_ms();
        let mut st = self.st();
        let id = st.next_id();
        st.violations.push(Violation { id, time_ms, request, path: path.to_owned(), rule: rule.to_owned(), detail });
        drop(st);
        self.bump();
    }

    /// Waits until `check` returns `Some`, re-evaluating it whenever the state changes.
    pub async fn wait_for<T>(&self, timeout: Duration, mut check: impl FnMut(&mut State) -> Option<T>) -> Option<T> {
        let mut rx = self.version.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            rx.borrow_and_update();
            if let Some(v) = check(&mut self.st()) {
                return Some(v);
            }
            match tokio::time::timeout_at(deadline, rx.changed()).await {
                Ok(Ok(())) => {}
                _ => return check(&mut self.st()),
            }
        }
    }

    /// Finds the fault rule for a request, counting it as used.
    pub fn take_fault(&self, path: &str, class: RequestClass) -> Option<FaultRule> {
        let mut st = self.st();
        let idx = st.faults.iter().position(|r| fault_matches(r, path, class))?;
        let rule = &mut st.faults[idx];
        if rule.skip > 0 {
            rule.skip -= 1;
            return None;
        }
        let out = rule.clone();
        if let Some(times) = &mut rule.times {
            *times = times.saturating_sub(1);
            if *times == 0 {
                st.faults.remove(idx);
            }
        }
        Some(out)
    }
}

/// Coarse kind of a request, for fault targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestClass {
    UserRpc,
    ComputerRpc,
    Other,
}

fn fault_matches(rule: &FaultRule, path: &str, class: RequestClass) -> bool {
    match rule.target.as_str() {
        "*" => true,
        "rpc:user" => class == RequestClass::UserRpc,
        "rpc:computer" => class == RequestClass::ComputerRpc,
        t => path.contains(t),
    }
}

pub fn host_now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// A random token of `len` characters from the base62 alphabet.
pub fn random_token(len: usize) -> String {
    use rand::Rng;
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::thread_rng();
    (0..len).map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char).collect()
}

/// Shortens text for logs.
pub fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… ({} bytes)", &text[..end], text.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fault_rules_parse_and_count() {
        let rule: FaultRule = serde_json::from_str(
            r#"{"target":"PollGrokBot","times":2,"skip":1,"action":"connect","code":"unavailable"}"#,
        )
        .unwrap();
        assert_eq!(rule.times, Some(2));
        assert!(matches!(rule.action, FaultAction::Connect { ref code, .. } if code == "unavailable"));
        let inner = Inner::new(Config::default(), false);
        inner.st().faults.push(rule);
        let path = "/aiserver.v1.GrokBotService/PollGrokBotUserComputerRequests";
        assert!(inner.take_fault("/auth/poll", RequestClass::Other).is_none());
        assert!(inner.take_fault(path, RequestClass::ComputerRpc).is_none(), "skipped once");
        assert!(inner.take_fault(path, RequestClass::ComputerRpc).is_some());
        assert!(inner.take_fault(path, RequestClass::ComputerRpc).is_some());
        assert!(inner.take_fault(path, RequestClass::ComputerRpc).is_none(), "used up");
        assert!(inner.st().faults.is_empty());

        let all: FaultRule = serde_json::from_str(r#"{"target":"rpc:user","delay_ms":5,"action":"pass"}"#).unwrap();
        inner.st().faults.push(all);
        assert!(inner.take_fault(path, RequestClass::ComputerRpc).is_none());
        assert!(inner.take_fault("/x", RequestClass::UserRpc).is_some());
        assert!(inner.take_fault("/x", RequestClass::UserRpc).is_some(), "no count: stays");
        let t: FaultRule = serde_json::from_str(r#"{"target":"*","action":"truncate","after_bytes":10}"#).unwrap();
        assert_eq!(t.action, FaultAction::Truncate { after_bytes: 10 });
    }

    #[test]
    fn clip_respects_char_boundaries() {
        assert_eq!(clip("short", 10), "short");
        assert!(clip("ééééé", 3).starts_with('é'));
    }
}
