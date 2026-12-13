//! `fakegrok`: an emulator of everything a MicroStation talks to.
//!
//! * auth REST (`/auth/login_intent`, `/auth/poll` with real DPoP verification, `/oauth/token`
//!   with rotation), the user RPCs and the computer channel of `api2.cursor.sh`;
//! * chats, dictation and speech synthesis of the same host;
//! * the login page of `cursor.com`;
//! * the realtime voice WebSocket of `api.x.ai`;
//! * a control API (HTTP+JSON, and the same operations as methods of [`Api`]) to approve
//!   logins, queue requests for a computer, script replies, inject faults and inspect what the
//!   client did.
//!
//! In-process use:
//!
//! ```no_run
//! # async fn demo() -> Result<(), String> {
//! use fakegrok::{computer::EnqueueSpec, Fake, Options};
//! let fake = Fake::start(Options::for_tests()).await?;
//! println!("point the client at {}", fake.urls().api);
//! // ... the client logs in ...
//! fake.approve_all();
//! // ... registers and connects ...
//! let machine = fake.wait_online("first", std::time::Duration::from_secs(10)).await?;
//! let id = fake.enqueue(&machine, EnqueueSpec::shell("uname -a"))?;
//! let result = fake.wait_request(&id, std::time::Duration::from_secs(10)).await.ok_or("timeout")?;
//! println!("{}", result.stdout);
//! # Ok(()) }
//! ```

pub mod auth;
pub mod chats;
pub mod computer;
pub mod config;
pub mod control;
pub mod ctl;
pub mod dashboard;
pub mod headers;
pub mod http;
pub mod net;
pub mod sim;
pub mod skills;
pub mod speech;
pub mod state;
pub mod statsig;
pub mod tls;
pub mod voice;
pub mod web;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

pub use crate::config::Config;
use crate::http::{ListenerInfo, Role};
use crate::state::{FaultRule, Inner, LogEntry, NetFaultsConfig, Urls, Violation};
pub use crate::tls::TlsProfile;

/// How to start the emulator.
#[derive(Debug, Clone)]
pub struct Options {
    /// Address the protocol listeners bind to.
    pub bind: IpAddr,
    /// Port of the HTTPS listener (0 = any free port); `None` disables it.
    pub tls_port: Option<u16>,
    /// Port of the plain-HTTP listener for early firmware bring-up; `None` disables it.
    pub plain_port: Option<u16>,
    /// Separate HTTPS ports for the website (login page) and the x.ai realtime host. When set,
    /// each listener serves only its own host's paths, as in production.
    pub web_tls_port: Option<u16>,
    pub xai_tls_port: Option<u16>,
    /// Address and port of the control API; `None` disables the HTTP control API.
    pub control_bind: IpAddr,
    pub control_port: Option<u16>,
    /// Host name or IP the client uses to reach this machine; goes into the printed URLs and
    /// the certificate. Default: the bind address, or 127.0.0.1 for a wildcard bind.
    pub public_host: Option<String>,
    /// Additional subject alternative names for the leaf certificate.
    pub sans: Vec<String>,
    /// Where the CA and keys live.
    pub state_dir: PathBuf,
    pub tls_profile: TlsProfile,
    pub config: Config,
    /// Log every request to stderr.
    pub verbose: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
            tls_port: Some(8443),
            plain_port: Some(8080),
            web_tls_port: None,
            xai_tls_port: None,
            control_bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
            control_port: Some(8090),
            public_host: None,
            sans: Vec::new(),
            state_dir: default_state_dir(),
            tls_profile: TlsProfile::Production,
            config: Config::default(),
            verbose: false,
        }
    }
}

impl Options {
    /// Loopback, ephemeral ports, a PKI shared by all tests of the process tree.
    pub fn for_tests() -> Self {
        Self {
            tls_port: Some(0),
            plain_port: Some(0),
            control_port: Some(0),
            state_dir: std::env::temp_dir().join("fakegrok-test-pki"),
            ..Self::default()
        }
    }
}

pub fn default_state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FAKEGROK_STATE_DIR") {
        return PathBuf::from(dir);
    }
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("fakegrok")
}

/// The operations of the control API as a Rust API. [`Fake`] derefs to it.
#[derive(Clone)]
pub struct Api {
    pub inner: Arc<Inner>,
}

impl Api {
    // --- configuration ----------------------------------------------------------------------

    pub fn urls(&self) -> Urls {
        self.inner.urls()
    }

    pub fn config(&self) -> Config {
        self.inner.cfg()
    }

    /// Changes configuration fields, e.g. `json!({"access_ttl_secs": 3})`.
    pub fn update_config(&self, patch: Value) -> Result<Config, String> {
        let next = self.inner.cfg().patched(&patch)?;
        *self.inner.cfg.write().expect("config lock") = next.clone();
        self.inner.bump();
        Ok(next)
    }

    // --- auth -------------------------------------------------------------------------------

    pub fn logins(&self) -> Vec<auth::Login> {
        self.inner.st().auth.logins.values().cloned().collect()
    }

    /// Approves (or denies) pending logins; returns the affected login uuids.
    pub fn decide_login(&self, selector: &auth::LoginSelector, approve: bool) -> Vec<String> {
        let hit = self.inner.st().auth.decide(selector, approve);
        self.inner.bump();
        hit
    }

    pub fn approve_code(&self, short_code: &str) -> bool {
        !self.decide_login(&auth::LoginSelector { short_code: Some(short_code.to_owned()), ..Default::default() }, true).is_empty()
    }

    pub fn approve_all(&self) -> usize {
        self.decide_login(&auth::LoginSelector { all: true, ..Default::default() }, true).len()
    }

    /// Waits for a pending login to show up.
    pub async fn wait_pending_login(&self, timeout: Duration) -> Option<auth::Login> {
        self.inner.wait_for(timeout, |st| st.auth.logins.values().find(|l| l.state == auth::LoginState::Pending).cloned()).await
    }

    pub fn sessions(&self) -> Vec<auth::Session> {
        self.inner.st().auth.sessions.values().cloned().collect()
    }

    /// Revokes all sessions: the next refresh answers `shouldLogout`.
    pub fn revoke_sessions(&self) -> usize {
        self.inner.st().auth.revoke(None)
    }

    /// Invalidates all access tokens (refresh tokens stay valid): user RPCs answer
    /// `unauthenticated` until the client refreshes.
    pub fn expire_access_tokens(&self) -> usize {
        let now = self.inner.now_ms();
        self.inner.st().auth.expire_access_tokens(now)
    }

    /// Lets every voice call secret minted so far expire, as its lifetime
    /// (`voice_secret_ttl_secs`) would: a dial with one is refused as `unauthenticated`.
    pub fn expire_voice_secrets(&self) -> usize {
        let now = self.inner.now_secs();
        self.inner.st().voice.expire_secrets(now)
    }

    // --- computers --------------------------------------------------------------------------

    pub fn computers(&self) -> Value {
        let now = self.inner.now_ms();
        Value::Array(self.inner.st().computer.machines.values().map(|m| m.to_json(now)).collect())
    }

    pub fn computer(&self, machine: &str) -> Result<Value, String> {
        let now = self.inner.now_ms();
        let st = self.inner.st();
        let id = st.computer.resolve(machine)?;
        Ok(st.computer.machines[&id].to_json(now))
    }

    /// Waits until the computer has a connected Watch stream; returns its machine id.
    pub async fn wait_online(&self, machine: &str, timeout: Duration) -> Result<String, String> {
        let found = self
            .inner
            .wait_for(timeout, |st| {
                let id = st.computer.resolve(machine).ok()?;
                st.computer.machines[&id].online().then_some(id)
            })
            .await;
        found.ok_or_else(|| format!("computer {machine:?} did not come online within {timeout:?}"))
    }

    /// Waits until the computer has no Watch stream.
    pub async fn wait_offline(&self, machine: &str, timeout: Duration) -> bool {
        self.inner
            .wait_for(timeout, |st| {
                let id = st.computer.resolve(machine).ok()?;
                (!st.computer.machines[&id].online()).then_some(())
            })
            .await
            .is_some()
    }

    /// Queues a request for a computer; returns the request id.
    pub fn enqueue(&self, machine: &str, spec: computer::EnqueueSpec) -> Result<String, String> {
        computer::enqueue(&self.inner, machine, spec)
    }

    pub fn request(&self, request_id: &str) -> Option<computer::RequestRecord> {
        self.inner.st().computer.requests.get(request_id).cloned()
    }

    pub fn requests(&self) -> Vec<computer::RequestRecord> {
        let st = self.inner.st();
        st.computer.order.iter().filter_map(|id| st.computer.requests.get(id)).cloned().collect()
    }

    /// Waits until the computer closed the request; `None` on timeout.
    pub async fn wait_request(&self, request_id: &str, timeout: Duration) -> Option<computer::RequestRecord> {
        self.inner.wait_for(timeout, |st| st.computer.requests.get(request_id).filter(|r| r.is_done()).cloned()).await
    }

    /// Waits until `check` accepts the request's record (e.g. "has produced some stdout").
    pub async fn wait_request_until(
        &self,
        request_id: &str,
        timeout: Duration,
        mut check: impl FnMut(&computer::RequestRecord) -> bool,
    ) -> Option<computer::RequestRecord> {
        self.inner.wait_for(timeout, |st| st.computer.requests.get(request_id).filter(|r| check(r)).cloned()).await
    }

    pub fn drop_watch(&self, machine: Option<&str>, how: computer::WatchEnd) -> usize {
        computer::drop_watch(&self.inner, machine, how)
    }

    pub fn revoke_credentials(&self, machine: &str) -> Result<usize, String> {
        computer::revoke_credentials(&self.inner, machine)
    }

    pub fn remove_computer(&self, machine: &str) -> Result<(), String> {
        computer::remove_machine(&self.inner, machine)
    }

    pub fn set_permission(&self, machine: &str, mode: &str) -> Result<(), String> {
        if !matches!(mode, "ask" | "always" | "never") {
            return Err(format!("permission {mode:?}, want ask, always or never"));
        }
        let mut st = self.inner.st();
        let id = st.computer.resolve(machine)?;
        st.computer.machines.get_mut(&id).expect("resolved").permission = Some(mode.to_owned());
        Ok(())
    }

    // --- faults and inspection --------------------------------------------------------------

    /// Adds a fault rule; returns its id.
    pub fn add_fault(&self, mut rule: FaultRule) -> u64 {
        let mut st = self.inner.st();
        rule.id = st.next_id();
        let id = rule.id;
        st.faults.push(rule);
        id
    }

    /// Adds a fault rule from its JSON form, e.g.
    /// `json!({"target": "PollGrokBot", "times": 2, "action": "connect", "code": "unavailable"})`.
    pub fn add_fault_json(&self, rule: Value) -> Result<u64, String> {
        Ok(self.add_fault(serde_json::from_value(rule).map_err(|e| e.to_string())?))
    }

    pub fn faults(&self) -> Vec<FaultRule> {
        self.inner.st().faults.clone()
    }

    pub fn clear_faults(&self) {
        self.inner.st().faults.clear();
        self.inner.net.set(NetFaultsConfig::default());
    }

    pub fn set_net_faults(&self, config: NetFaultsConfig) {
        self.inner.net.set(config);
    }

    pub fn violations(&self) -> Vec<Violation> {
        self.inner.st().violations.clone()
    }

    pub fn clear_violations(&self) {
        self.inner.st().violations.clear();
    }

    pub fn log(&self) -> Vec<LogEntry> {
        self.inner.st().log.iter().cloned().collect()
    }

    /// The log entries of requests whose path contains `needle`.
    pub fn log_of(&self, needle: &str) -> Vec<LogEntry> {
        self.inner.st().log.iter().filter(|e| e.path.contains(needle)).cloned().collect()
    }

    pub fn clear_log(&self) {
        self.inner.st().log.clear();
    }

    pub fn tls_failures(&self) -> Vec<(i64, String)> {
        self.inner.st().tls_failures.clone()
    }

    // --- chats ------------------------------------------------------------------------------

    /// Scripts the bot's next turn for an agent.
    pub fn script_reply(&self, agent_id: &str, script: chats::ReplyScript) {
        self.inner.st().chats.scripts.entry(agent_id.to_owned()).or_default().push_back(script);
    }

    /// The bot writes a message on its own.
    pub fn say(&self, agent_id: &str, session_id: &str, script: chats::ReplyScript) -> Result<(), String> {
        if !self.inner.st().chats.agents.iter().any(|a| a.agent.agent_id == agent_id) {
            return Err(format!("no bot {agent_id:?}"));
        }
        chats::start_turn(&self.inner, agent_id, session_id, None, script);
        Ok(())
    }

    pub fn transcript(&self, agent_id: &str, session_id: &str) -> Value {
        self.inner.st().chats.transcript_json(agent_id, session_id)
    }

    /// Every message accepted by `SendGrokBotUserMessage`.
    pub fn sent_messages(&self) -> Vec<Value> {
        self.inner.st().chats.sent.clone()
    }

    pub fn agents(&self) -> Value {
        self.inner.st().chats.agents_json()
    }

    /// Replaces or extends the roster: bots (avatar, unread state, preview), their sessions and
    /// transcript rows. Watchers are not told: seed before the client connects.
    pub fn seed_chats(&self, spec: chats::SeedSpec) -> Result<usize, String> {
        let n = self.inner.st().chats.seed(spec)?;
        self.inner.bump();
        Ok(n)
    }

    /// Sets what a bot is doing right now (running, composing, activity) and tells the watchers.
    pub fn set_live_state(&self, spec: chats::LiveSpec) -> Result<(), String> {
        chats::set_live_state(&self.inner, spec)
    }

    /// Ends every transcript watch stream (`graceful`: with `unavailable`, else cut).
    pub fn drop_transcript_watch(&self, graceful: bool) {
        let _ = self.inner.chat_events.send(chats::ChatEvent::Drop { graceful });
    }

    // --- speech and voice -------------------------------------------------------------------

    pub fn script_stt(&self, script: speech::SttScript) {
        self.inner.st().speech.stt_scripts.push_back(script);
    }

    /// The next `TextToSpeech` answers with this clip (any encoded audio) instead of the
    /// synthetic one.
    pub fn script_tts_clip(&self, audio: Vec<u8>, mime_type: &str) {
        self.inner.st().speech.tts_clips.push_back((audio, mime_type.to_owned()));
    }

    /// Every `TextToSpeech` request received, as JSON.
    pub fn tts_requests(&self) -> Vec<Value> {
        self.inner.st().speech.tts_requests.clone()
    }

    pub fn recordings(&self) -> Vec<speech::Recording> {
        self.inner.st().speech.recordings.clone()
    }

    pub fn recording(&self, id: u64) -> Option<speech::Recording> {
        self.inner.st().speech.recordings.iter().find(|r| r.id == id).cloned()
    }

    pub async fn wait_recording(&self, source: &str, timeout: Duration) -> Option<speech::Recording> {
        self.inner.wait_for(timeout, |st| st.speech.recordings.iter().rev().find(|r| r.source == source).cloned()).await
    }

    pub fn script_voice(&self, script: voice::VoiceScript) {
        self.inner.st().voice.scripts.push_back(script);
    }

    /// What the next `send_task` relay comes to (accepted, its answer later in the chat, or
    /// refused).
    pub fn script_task(&self, script: voice::TaskScript) {
        self.inner.st().voice.tasks.push_back(script);
    }

    /// The bot writes to a channel of its main chat (`voice:<call id>`: into that call). The
    /// same `entry_id` again updates the row.
    pub fn channel_message(&self, agent_id: &str, channel: &str, text: &str, entry_id: Option<&str>) {
        chats::add_channel_message(&self.inner, agent_id, channel, text, entry_id);
    }

    /// Every `RecordGrokBotVoiceCall` received: `{agent_id, call_id, record}`.
    pub fn voice_records(&self) -> Vec<Value> {
        self.inner.st().voice.records.clone()
    }

    /// Every harness tool call received (`VoiceCallHarnessTool`), as JSON.
    pub fn voice_tool_calls(&self) -> Vec<Value> {
        self.inner.st().voice.tool_calls.clone()
    }

    /// Every `MintSandVoiceCallSecret` request received, as JSON.
    pub fn voice_mints(&self) -> Vec<Value> {
        self.inner.st().voice.mints.clone()
    }

    pub fn calls(&self) -> Vec<voice::CallRecord> {
        self.inner.st().voice.calls.clone()
    }

    pub fn call_command(&self, call: Option<u64>, command: voice::CallCommand) -> Result<u64, String> {
        self.inner.st().voice.command(call, command)
    }

    /// Everything about the running emulator in one JSON document.
    pub fn info(&self) -> Value {
        json!({"urls": self.urls(), "config": self.config()})
    }
}

/// A running emulator. Dropping it stops the listeners.
pub struct Fake {
    api: Api,
    tasks: Vec<JoinHandle<()>>,
    pub tls: Option<tls::TlsMaterial>,
    /// Bound addresses by listener name (`tls`, `plain`, `web-tls`, `xai-tls`, `control`).
    pub addrs: Vec<(String, SocketAddr)>,
}

impl Deref for Fake {
    type Target = Api;

    fn deref(&self) -> &Api {
        &self.api
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

fn url_host(host: &str) -> String {
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V6(v6)) => format!("[{v6}]"),
        _ => host.to_owned(),
    }
}

impl Fake {
    pub async fn start(opts: Options) -> Result<Fake, String> {
        let inner = Arc::new(Inner::new(opts.config.clone(), opts.verbose));
        let public_host = opts.public_host.clone().unwrap_or_else(|| {
            if opts.bind.is_unspecified() {
                "127.0.0.1".to_owned()
            } else {
                opts.bind.to_string()
            }
        });

        let wants_tls = opts.tls_port.is_some() || opts.web_tls_port.is_some() || opts.xai_tls_port.is_some();
        let (material, server_config) = if wants_tls {
            let mut sans: Vec<String> = vec!["localhost".into(), "127.0.0.1".into(), "::1".into(), public_host.clone()];
            if !opts.bind.is_unspecified() {
                sans.push(opts.bind.to_string());
            }
            // The production names, for setups that redirect DNS instead of changing URLs.
            sans.extend(["api2.cursor.sh", "cursor.com", "api.x.ai"].map(String::from));
            sans.extend(opts.sans.iter().cloned());
            let mut unique = Vec::new();
            for san in sans {
                if !unique.contains(&san) {
                    unique.push(san);
                }
            }
            // RSA key generation is CPU-bound; keep it off the async workers.
            let dir = opts.state_dir.clone();
            let material = tokio::task::spawn_blocking(move || tls::load_or_create(&dir, &unique)).await.map_err(|e| e.to_string())??;
            let config = tls::server_config(&material, opts.tls_profile)?;
            (Some(material), Some(config))
        } else {
            (None, None)
        };

        let mut tasks = Vec::new();
        let mut addrs = Vec::new();
        let mut bound = |name: &str, addr: SocketAddr| addrs.push((name.to_owned(), addr));
        let mut urls = Urls::default();
        let host = url_host(&public_host);

        let mut listen = Vec::new();
        if let Some(port) = opts.tls_port {
            let mut roles = vec![Role::Api];
            if opts.web_tls_port.is_none() {
                roles.push(Role::Web);
            }
            if opts.xai_tls_port.is_none() {
                roles.push(Role::Xai);
            }
            listen.push(("tls", opts.bind, port, true, roles));
        }
        if let Some(port) = opts.web_tls_port {
            listen.push(("web-tls", opts.bind, port, true, vec![Role::Web]));
        }
        if let Some(port) = opts.xai_tls_port {
            listen.push(("xai-tls", opts.bind, port, true, vec![Role::Xai]));
        }
        if let Some(port) = opts.plain_port {
            listen.push(("plain", opts.bind, port, false, vec![Role::Api, Role::Web, Role::Xai]));
        }
        if let Some(port) = opts.control_port {
            listen.push(("control", opts.control_bind, port, false, vec![Role::Control]));
        }

        for (name, ip, port, is_tls, roles) in listen {
            let listener = TcpListener::bind(SocketAddr::new(ip, port)).await.map_err(|e| format!("cannot bind {name} listener to {ip}:{port}: {e}"))?;
            let addr = listener.local_addr().map_err(|e| e.to_string())?;
            bound(name, addr);
            let p = addr.port();
            match name {
                "tls" => {
                    urls.api = format!("https://{host}:{p}");
                    if roles.contains(&Role::Web) {
                        urls.website = urls.api.clone();
                    }
                    if roles.contains(&Role::Xai) {
                        urls.xai_ws = format!("wss://{host}:{p}");
                    }
                }
                "web-tls" => urls.website = format!("https://{host}:{p}"),
                "xai-tls" => urls.xai_ws = format!("wss://{host}:{p}"),
                "plain" => {
                    urls.api_plain = format!("http://{host}:{p}");
                    urls.website_plain = urls.api_plain.clone();
                    urls.xai_ws_plain = format!("ws://{host}:{p}");
                }
                _ => urls.control = format!("http://{}:{p}", url_host(&ip.to_string())),
            }
            let info = Arc::new(ListenerInfo { name: name.to_owned(), tls: is_tls, roles, addr });
            let tls_config = if is_tls { server_config.clone() } else { None };
            tasks.push(tokio::spawn(net::serve(inner.clone(), listener, info, tls_config)));
        }
        if let Some(m) = &material {
            urls.ca_pem = m.dir.join("ca.pem").display().to_string();
            urls.ca_der = m.dir.join("ca.der").display().to_string();
        }
        *inner.urls.write().expect("urls lock") = urls;
        Ok(Fake { api: Api { inner }, tasks, tls: material, addrs })
    }

    pub fn api(&self) -> Api {
        self.api.clone()
    }

    /// The CA certificate in PEM, for clients that should trust this server.
    pub fn ca_pem(&self) -> &str {
        self.tls.as_ref().map_or("", |m| m.ca_pem.as_str())
    }

    pub fn ca_der(&self) -> &[u8] {
        self.tls.as_ref().map_or(&[], |m| m.ca_der.as_slice())
    }

    /// The startup banner: what to configure the firmware with.
    pub fn banner(&self) -> String {
        let u = self.urls();
        let mut out = String::from("fakegrok is running. Configure the client with:\n");
        let mut line = |label: &str, tls: &str, plain: &str| {
            if !tls.is_empty() {
                out.push_str(&format!("  {label:<34} {tls}\n"));
            }
            if !plain.is_empty() {
                out.push_str(&format!("  {:<34} {plain}\n", format!("{label} (plain HTTP)")));
            }
        };
        line("API base (for api2.cursor.sh)", &u.api, &u.api_plain);
        line("Website base (for cursor.com)", &u.website, &u.website_plain);
        line("Realtime base (for api.x.ai)", &u.xai_ws, &u.xai_ws_plain);
        if !u.control.is_empty() {
            out.push_str(&format!("  {:<34} {}\n", "Control API", u.control));
        }
        if let Some(m) = &self.tls {
            out.push_str(&format!("  {:<34} {} (DER: {})\n", "Test CA to pin", u.ca_pem, u.ca_der));
            out.push_str(&format!("  {:<34} {}\n", "Certificate names", m.sans.join(", ")));
        }
        out
    }

    /// Stops the listeners and their connections.
    pub fn shutdown(self) {}
}
