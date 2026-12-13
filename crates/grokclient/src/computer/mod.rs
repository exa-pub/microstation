//! The computer channel (spec §3): the station registers as a remote "computer" and serves the
//! agent's requests.
//!
//! * [`Station`] is what the embedder implements: run a shell command, read and list files,
//!   receive and send files. [`PermissionPrompt`] asks the local user in `ask` mode.
//! * [`Broker`] does the protocol: privacy check, registration, credential issue and renewal,
//!   the Watch stream with its watchdogs and backoffs, Poll with acknowledgements, admission,
//!   Submit with batching, exec heartbeats, keep-alives, cancellation, shutdown.
//! * [`poll`] is the streaming parser that lets a 100 MiB upload pass through a few kilobytes
//!   of RAM; [`exec`] and [`frames`] hold the wire formats.

pub mod exec;
pub mod frames;
pub mod poll;

mod broker;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use embassy_time::Duration;

pub use broker::Broker;
pub use exec::AbortReason;

use crate::error::{Error, Result};
use crate::http::ConnConfig;
use crate::session::{uuid_v4, Rng, StoreError};

/// The standing permission for requests from the agent (spec §3.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Permission {
    /// Ask the local user for each request ([`PermissionPrompt`]).
    #[default]
    Ask,
    Always,
    Never,
}

impl Permission {
    pub fn as_str(self) -> &'static str {
        match self {
            Permission::Ask => "ask",
            Permission::Always => "always",
            Permission::Never => "never",
        }
    }

    pub fn parse(text: &str) -> Option<Permission> {
        match text {
            "ask" => Some(Permission::Ask),
            "always" => Some(Permission::Always),
            "never" => Some(Permission::Never),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Machine identity
// ---------------------------------------------------------------------------------------------

/// A computer credential kept across restarts (it lives 14 days; issuing one per boot is
/// wasteful).
#[derive(Clone, PartialEq, Eq)]
pub struct CachedCredential {
    pub credential: String,
    pub expires_at_ms: u64,
    pub server_authoritative: bool,
    /// `sha256(sub + "\0" + team_id)` of the account it was issued to.
    pub account_scope: String,
    /// Base URL of the backend it was issued by.
    pub backend: String,
}

impl fmt::Debug for CachedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedCredential")
            .field("credential", &"<redacted>")
            .field("expires_at_ms", &self.expires_at_ms)
            .field("server_authoritative", &self.server_authoritative)
            .finish_non_exhaustive()
    }
}

/// The station's identity as a computer. `machine_id` *is* the computer: losing it creates a
/// new one in the account.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MachineRecord {
    /// Random UUIDv4, created once.
    pub machine_id: String,
    pub credential: Option<CachedCredential>,
}

impl MachineRecord {
    /// A compact binary form for key-value stores.
    pub fn to_bytes(&self) -> Vec<u8> {
        fn field(out: &mut Vec<u8>, tag: u8, data: &[u8]) {
            out.push(tag);
            out.extend_from_slice(&(data.len() as u16).to_le_bytes());
            out.extend_from_slice(data);
        }
        let mut out = alloc::vec![1u8];
        field(&mut out, 1, self.machine_id.as_bytes());
        if let Some(c) = &self.credential {
            field(&mut out, 2, c.credential.as_bytes());
            field(&mut out, 3, &c.expires_at_ms.to_le_bytes());
            field(&mut out, 4, &[u8::from(c.server_authoritative)]);
            field(&mut out, 5, c.account_scope.as_bytes());
            field(&mut out, 6, c.backend.as_bytes());
        }
        out
    }

    /// Reverses [`MachineRecord::to_bytes`].
    pub fn from_bytes(mut data: &[u8]) -> Option<Self> {
        if data.first() != Some(&1) {
            return None;
        }
        data = &data[1..];
        let mut machine_id = String::new();
        let mut cred = CachedCredential {
            credential: String::new(),
            expires_at_ms: 0,
            server_authoritative: false,
            account_scope: String::new(),
            backend: String::new(),
        };
        while !data.is_empty() {
            if data.len() < 3 {
                return None;
            }
            let (tag, len) = (data[0], u16::from_le_bytes([data[1], data[2]]) as usize);
            let value = data.get(3..3 + len)?;
            data = &data[3 + len..];
            let text = || core::str::from_utf8(value).ok().map(String::from);
            match tag {
                1 => machine_id = text()?,
                2 => cred.credential = text()?,
                3 => cred.expires_at_ms = u64::from_le_bytes(value.try_into().ok()?),
                4 => cred.server_authoritative = value.first().is_some_and(|b| *b != 0),
                5 => cred.account_scope = text()?,
                6 => cred.backend = text()?,
                _ => {}
            }
        }
        if machine_id.is_empty() {
            return None;
        }
        Some(Self {
            machine_id,
            credential: (!cred.credential.is_empty()).then_some(cred),
        })
    }
}

/// Persistence of the [`MachineRecord`].
pub trait MachineStore {
    async fn load(&self) -> core::result::Result<Option<MachineRecord>, StoreError>;
    async fn save(&self, record: &MachineRecord) -> core::result::Result<(), StoreError>;
}

/// Loads the machine record, creating (and saving) a new identity on first use.
pub async fn load_or_create_machine<M: MachineStore>(
    store: &M,
    rng: &dyn Rng,
) -> Result<MachineRecord> {
    if let Some(record) = store.load().await.map_err(|_| Error::Store)? {
        if !record.machine_id.is_empty() {
            return Ok(record);
        }
    }
    let record = MachineRecord {
        machine_id: uuid_v4(rng),
        credential: None,
    };
    store.save(&record).await.map_err(|_| Error::Store)?;
    Ok(record)
}

// ---------------------------------------------------------------------------------------------
// The station
// ---------------------------------------------------------------------------------------------

/// What happens when the soft timeout of a shell command expires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnTimeout {
    /// Abort the command.
    #[default]
    Cancel,
    /// Let it continue as a background job.
    Background,
}

/// A foreground shell command to run.
#[derive(Debug, Clone)]
pub struct ShellRequest<'a> {
    /// Identifies this run for [`Station::cancel`].
    pub exec_id: u32,
    pub command: &'a str,
    /// Working directory; `None` = the session's current directory. If it does not exist the
    /// station runs the command in its root and first writes
    /// `working directory X does not exist on this machine; running in ROOT instead\n` to stderr.
    pub cwd: Option<&'a str>,
    /// Extra exported variables (`CURSOR_AGENT=1`, `SAND_AGENT=1`).
    pub env: &'a [(&'a str, &'a str)],
    /// Soft timeout.
    pub timeout: Option<Duration>,
    pub on_timeout: OnTimeout,
    /// Hard timeout, from the start: the command is always aborted when it expires.
    pub hard_timeout: Option<Duration>,
    /// The agent's label for the command, if any.
    pub description: Option<&'a str>,
}

/// Receives the output of a shell command as raw bytes, in the order written.
pub trait ShellOutput {
    async fn stdout(&mut self, data: &[u8]);
    async fn stderr(&mut self, data: &[u8]);
}

/// How a shell command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellOutcome {
    /// Ran to completion with this exit status (non-zero is a result, not an error).
    Exited(u32),
    /// Aborted; nothing of it is running any more.
    Aborted(AbortReason),
    /// The soft timeout expired and the command continues as a background job.
    Backgrounded(BackgroundShell),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellExit {
    pub outcome: ShellOutcome,
    /// The session's working directory after the command.
    pub cwd: String,
}

/// A background command to start.
#[derive(Debug, Clone)]
pub struct BackgroundRequest<'a> {
    pub command: &'a str,
    pub cwd: Option<&'a str>,
    pub description: Option<&'a str>,
}

/// A started background job. Its output goes to `<terminals_folder>/<shell_id>.txt`, which the
/// agent reads with Read/Ls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundShell {
    /// 1000..=999999.
    pub shell_id: u32,
    pub pid: Option<u32>,
    /// Working directory it runs in.
    pub cwd: String,
}

/// A text read (spec §3.7 "Read").
#[derive(Debug, Clone)]
pub struct ReadRequest<'a> {
    pub path: &'a str,
    /// 1-based first line; 0 and 1 both mean the first line; negative counts from the end.
    pub offset: Option<i64>,
    /// Number of lines.
    pub limit: Option<u64>,
    /// Stop at a line boundary before the output exceeds this many bytes.
    pub max_bytes: u64,
}

/// Receives the text of a read. Returns `false` once it is full: stop and report `truncated`.
pub trait TextSink {
    async fn write(&mut self, text: &[u8]) -> bool;
}

/// Facts about a completed text read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReadInfo {
    /// Absolute path of the file.
    pub path: String,
    /// Number of pieces when the whole file is split at `\n`.
    pub total_lines: u64,
    pub file_size: u64,
    pub truncated: bool,
    /// An offset or limit was applied.
    pub range_applied: bool,
}

/// Why a file operation was refused. The `Display` text is what the agent reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileError {
    NotFound,
    /// Not usable as asked; the reason in the desktop's words where one exists
    /// (`Path is a directory, not a file`, `File content is binary data, not text`).
    Invalid(String),
    PermissionDenied,
    /// The path is outside the directory file operations are confined to.
    OutsideRoot,
    /// Anything else, with a sentence for the agent.
    Other(String),
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FileError::NotFound => f.write_str("No such file or directory"),
            FileError::Invalid(reason) => f.write_str(reason),
            FileError::PermissionDenied => f.write_str("Permission denied"),
            FileError::OutsideRoot => {
                f.write_str("Path is outside the allowed local-exec root and was refused")
            }
            FileError::Other(text) => f.write_str(text),
        }
    }
}

/// Receives the entries of one directory. Returns `false` to stop the listing.
pub trait DirSink {
    fn entry(&mut self, name: &str, is_dir: bool) -> bool;
}

/// Where an upload is written. Data goes to a temporary place; only [`UploadSink::commit`]
/// makes it the file (atomically, creating parent directories).
pub trait UploadSink {
    async fn write(&mut self, data: &[u8]) -> core::result::Result<(), FileError>;
    async fn commit(self) -> core::result::Result<(), FileError>;
    async fn abort(self);
}

/// Where a download is read from.
pub trait DownloadSource {
    /// Total size if known (lets the broker refuse oversized files up front and mark the last
    /// chunk without reading ahead).
    fn size(&self) -> Option<u64>;
    /// Reads up to `buf.len()` bytes; 0 = end of file.
    async fn read(&mut self, buf: &mut [u8]) -> core::result::Result<usize, FileError>;
}

/// The machine behind the computer channel: an emulated shell over a virtual file system on
/// the device, `sh -c` and the host file system in `grokctl`.
///
/// All paths are as the agent sent them (absolute, or relative to the session's directory);
/// confining them to the root is the station's job ([`FileError::OutsideRoot`]).
pub trait Station {
    type Upload: UploadSink;
    type Download: DownloadSource;

    /// Runs a foreground command in the persistent shell session, streaming its output, until
    /// it exits, is aborted (timeouts, [`Station::cancel`]) or moves to the background.
    async fn exec_shell<O: ShellOutput>(&self, req: &ShellRequest<'_>, out: &mut O) -> ShellExit;

    /// Starts a detached command; `Err` carries a sentence for the agent.
    async fn spawn_background(
        &self,
        req: &BackgroundRequest<'_>,
    ) -> core::result::Result<BackgroundShell, String>;

    /// Stops a background job. Returns whether it was running.
    async fn kill_background(&self, shell_id: u32) -> bool;

    /// Reads a text file (or a range of its lines) into `out`.
    async fn read_file<W: TextSink>(
        &self,
        req: &ReadRequest<'_>,
        out: &mut W,
    ) -> core::result::Result<ReadInfo, FileError>;

    /// Lists one directory (not recursive) into `out` and returns its absolute path.
    async fn list_dir<D: DirSink>(
        &self,
        path: &str,
        out: &mut D,
    ) -> core::result::Result<String, FileError>;

    /// Opens the destination of an upload of `size` bytes.
    async fn begin_upload(
        &self,
        path: &str,
        size: u64,
    ) -> core::result::Result<Self::Upload, FileError>;

    /// Opens a file for download.
    async fn open_download(&self, path: &str) -> core::result::Result<Self::Download, FileError>;

    /// Asks the foreground command started with this `exec_id` to stop. Called at most once per
    /// run; [`Station::exec_shell`] should then return [`ShellOutcome::Aborted`] promptly. If it
    /// does not within the grace period, its future is dropped.
    fn cancel(&self, exec_id: u32);

    /// Whether a directory exists (reported as `cwd_state` when a shell request fails).
    async fn dir_exists(&self, path: &str) -> bool;
}

// ---------------------------------------------------------------------------------------------
// Permission prompt
// ---------------------------------------------------------------------------------------------

/// What kind of request something is, for prompts and events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    Shell,
    BackgroundShell,
    Read,
    List,
    Upload,
    Download,
    Other,
}

/// What the user is asked to allow.
#[derive(Debug, Clone)]
pub struct PermissionRequest<'a> {
    pub kind: RequestKind,
    /// One line, e.g. `Run "ls -la" in "/sd"`.
    pub description: &'a str,
}

/// The user's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    AllowOnce,
    /// Allow, and switch the standing permission to `always` for this run.
    AllowAlways,
    Deny,
}

/// Asks the local user (a dialog on the device, a terminal question in `grokctl`). Used only in
/// local `ask` mode. The broker bounds the wait ([`BrokerConfig::prompt_timeout`], then deny)
/// and drops the future if the request is cancelled meanwhile.
pub trait PermissionPrompt {
    async fn ask(&self, request: &PermissionRequest<'_>) -> Decision;
}

/// A prompt that always denies: for stations without a way to ask.
pub struct NoPrompt;

impl PermissionPrompt for NoPrompt {
    async fn ask(&self, _request: &PermissionRequest<'_>) -> Decision {
        Decision::Deny
    }
}

// ---------------------------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------------------------

/// What the broker is doing, for the UI's status line and activity toasts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerEvent {
    /// Registered and holding a credential; dialling the Watch stream.
    Connecting,
    /// The Watch stream got `connected`: the computer shows online.
    Connected,
    /// The Watch stream was lost; the next dial is in `delay_ms`.
    Reconnecting { delay_ms: u64, reason: &'static str },
    /// A request started to be served. `id` is local and increases by one per request.
    RequestStarted {
        id: u32,
        kind: RequestKind,
        description: String,
    },
    /// The request was closed; `ok` is false for refusals, errors and cancellations.
    RequestFinished { id: u32, ok: bool },
    /// An upload is arriving (reported at most every 64 KiB).
    UploadProgress {
        path: String,
        received: u64,
        total: u64,
    },
    /// A download is being sent.
    DownloadProgress {
        id: u32,
        sent: u64,
        total: Option<u64>,
    },
    /// The standing permission changed (the user answered "always").
    PermissionChanged(Permission),
    /// The broker stopped serving for good; the embedder decides what next (login screen,
    /// re-registration).
    Stopped,
}

/// Receives [`BrokerEvent`]s. Called from inside the broker's future: must not block; push into
/// a bounded channel and drop events when it is full.
pub trait BrokerEvents {
    fn event(&self, event: BrokerEvent);
}

impl BrokerEvents for () {
    fn event(&self, _event: BrokerEvent) {}
}

/// Coarse state of the broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerStatus {
    /// Privacy check, registration, credential.
    Starting,
    Connecting,
    Online,
    Stopped,
}

// ---------------------------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------------------------

/// The protocol's timing constants (spec appendix B). The defaults are the desktop's; tests
/// shrink them.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// No event for this long before `connected`: the stream is dead.
    pub watch_connect: Duration,
    /// No event for this long after `connected`: the stream is dead and the network suspect.
    pub watch_silence: Duration,
    /// Watch redial backoff: first value and cap (doubling, no jitter).
    pub watch_backoff: (Duration, Duration),
    /// Base and cap of the random delay after a stream went silent.
    pub silent_backoff: (Duration, Duration),
    /// Earliest redial after the credential was rejected.
    pub channel_retry: Duration,
    pub poll_deadline: Duration,
    /// Deadline of the poll after one that ran out of [`Timing::poll_deadline`].
    pub poll_long_deadline: Duration,
    pub safety_poll: Duration,
    /// Poll failure backoff: first value and cap.
    pub poll_backoff: (Duration, Duration),
    pub submit_deadline: Duration,
    /// Pause between the attempts of one Submit round (three attempts).
    pub submit_retry: Duration,
    /// Pauses while only closing frames are retried: first value and cap.
    pub closing_retry: (Duration, Duration),
    /// How long closing frames are retried: exec, file, Messages / local tool, desktop MCP.
    pub closing_budgets: [Duration; 4],
    /// A batch waits this long for more frames unless it holds a closing frame.
    pub batch_delay: Duration,
    pub exec_heartbeat: Duration,
    pub keepalive_tick: Duration,
    /// First keep-alive this long after admission.
    pub keepalive_first: Duration,
    /// Then this long after the server last accepted a frame of the request.
    pub keepalive_interval: Duration,
    pub keepalive_deadline: Duration,
    /// Pause after `resource_exhausted`.
    pub keepalive_pause: Duration,
    /// Credential renewal margin.
    pub credential_margin: Duration,
    /// Failed credential issue: first delay and cap (doubling, plus up to 25 % jitter).
    pub issue_backoff: (Duration, Duration),
    /// Deadlines of the start-up RPCs (privacy, register, permission) and of the issue.
    pub setup_deadline: Duration,
    pub issue_deadline: Duration,
    /// How long a cancelled command may take to stop before its future is dropped.
    pub cancel_grace: Duration,
    /// Shutdown: bound of the withdraw and of the final ack poll, and of the final Submit.
    pub shutdown_step: Duration,
    pub shutdown_submit: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        let s = Duration::from_secs;
        let ms = Duration::from_millis;
        Self {
            watch_connect: s(35),
            watch_silence: s(15),
            watch_backoff: (s(1), s(60)),
            silent_backoff: (s(2), s(60)),
            channel_retry: s(10),
            poll_deadline: s(10),
            poll_long_deadline: s(100),
            safety_poll: s(30),
            poll_backoff: (s(1), s(60)),
            submit_deadline: s(120),
            submit_retry: ms(200),
            closing_retry: (ms(500), s(4)),
            closing_budgets: [s(30), s(120), s(180), s(60)],
            batch_delay: ms(100),
            exec_heartbeat: s(3),
            keepalive_tick: ms(500),
            keepalive_first: s(1),
            keepalive_interval: s(3),
            keepalive_deadline: s(3),
            keepalive_pause: s(5),
            credential_margin: s(300),
            issue_backoff: (s(30), s(600)),
            setup_deadline: s(10),
            issue_deadline: s(20),
            cancel_grace: s(2),
            shutdown_step: ms(750),
            shutdown_submit: s(10),
        }
    }
}

/// Settings of a [`Broker`].
#[derive(Debug, Clone)]
pub struct BrokerConfig {
    /// Name shown in Grok Bot (trimmed, at most 100 code points). It is the one place to tell
    /// the agent what this machine is, e.g. `MicroStation (no bash: run "help")`.
    pub label: String,
    /// Absolute path of the directory file operations are confined to, as the station sees it.
    pub local_root: String,
    /// Where background shells write their output; default `<local_root>/terminals`.
    pub terminals_folder: Option<String>,
    /// The standing permission to start with.
    pub permission: Permission,
    /// A local veto: while the standing permission is [`Permission::Never`] nothing runs, also
    /// under a server-authoritative credential and also when the server marks a request as
    /// approved. Off by default (the server decides alone).
    pub never_is_final: bool,
    /// Also set the permission on the server at start-up
    /// (`UpdateSandMachineLocalToolPermission`); with a server-authoritative credential that
    /// setting is what decides.
    pub push_permission: bool,
    /// Announce `ai_tool_setup` in the hello (discovery requests
    /// are then answered with an error).
    pub announce_ai_tool_setup: bool,
    /// `limit` of Poll. 1 keeps a response to one request (one upload) at a time.
    pub poll_limit: u32,
    /// Requests that may wait while one runs; beyond that the agent is told "busy".
    pub max_waiting: usize,
    /// Largest upload accepted; larger ones are drained and refused with a sentence for the
    /// agent.
    pub max_upload_bytes: u64,
    /// Largest file sent.
    pub max_download_bytes: u64,
    /// File bytes per download frame (one frame per Submit).
    pub download_chunk: usize,
    /// Largest exec request JSON accepted.
    pub max_request_json: usize,
    /// Cap of the text returned by one read (the result then says `truncated`).
    pub max_read_bytes: usize,
    /// Shell output is sent in pieces of at most this many bytes (the protocol's cap is 16 kB).
    pub output_piece: usize,
    /// Output kept per stream of one command; the rest is dropped.
    pub max_output_bytes: u64,
    /// Bound of the queue of response frames (bytes); producers wait when it is full.
    pub outbox_bytes: usize,
    /// Largest serialized Submit request.
    pub submit_max_bytes: usize,
    /// How long a local permission prompt may stay unanswered before it counts as "deny".
    pub prompt_timeout: Duration,
    /// Default soft timeout of a shell command.
    pub shell_timeout: Duration,
    /// Default timeout of a directory listing and its name budget (characters).
    pub ls_timeout: Duration,
    pub ls_name_budget: usize,
    /// Recent queue ids remembered to ignore redeliveries.
    pub dedup_window: usize,
    /// Buffers and timeouts of the Watch connection (its events are a few bytes each).
    pub watch_conn: ConnConfig,
    pub timing: Timing,
}

impl Default for BrokerConfig {
    fn default() -> Self {
        Self {
            label: "MicroStation".into(),
            local_root: "/".into(),
            terminals_folder: None,
            permission: Permission::Ask,
            never_is_final: false,
            push_permission: true,
            announce_ai_tool_setup: true,
            poll_limit: 1,
            max_waiting: 8,
            max_upload_bytes: 4 * 1024 * 1024,
            max_download_bytes: 100 * 1024 * 1024,
            download_chunk: 16 * 1024,
            max_request_json: 16 * 1024,
            max_read_bytes: 32 * 1024,
            output_piece: 4096,
            max_output_bytes: 1024 * 1024,
            outbox_bytes: 64 * 1024,
            submit_max_bytes: 64 * 1024,
            prompt_timeout: Duration::from_secs(60),
            shell_timeout: Duration::from_secs(30),
            ls_timeout: Duration::from_secs(5),
            ls_name_budget: 2500,
            dedup_window: 256,
            watch_conn: ConnConfig {
                rx_buf: 1024,
                tx_buf: 2048,
                ..ConnConfig::default()
            },
            timing: Timing::default(),
        }
    }
}

/// `label` as the protocol wants it: trimmed, at most 100 code points, never empty.
pub fn clean_label(raw: &str) -> String {
    let cut: String = raw.trim().chars().take(100).collect();
    let cut = cut.trim();
    if cut.is_empty() {
        "this computer".into()
    } else {
        cut.into()
    }
}

/// `4.0 MiB`-style size for messages.
pub fn human_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        alloc::format!(
            "{}.{} MiB",
            bytes / (1024 * 1024),
            (bytes % (1024 * 1024)) * 10 / (1024 * 1024)
        )
    } else if bytes >= 1024 {
        alloc::format!("{}.{} KiB", bytes / 1024, (bytes % 1024) * 10 / 1024)
    } else {
        alloc::format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_record_round_trip() {
        let record = MachineRecord {
            machine_id: "00000000-0000-4000-8000-000000000000".into(),
            credential: Some(CachedCredential {
                credential: "SECRETCRED".into(),
                expires_at_ms: 1_766_500_000_000,
                server_authoritative: true,
                account_scope: "ab".repeat(32),
                backend: "https://api2.cursor.sh".into(),
            }),
        };
        assert_eq!(
            MachineRecord::from_bytes(&record.to_bytes()),
            Some(record.clone())
        );
        let bare = MachineRecord {
            machine_id: "m".into(),
            credential: None,
        };
        assert_eq!(MachineRecord::from_bytes(&bare.to_bytes()), Some(bare));
        let bytes = record.to_bytes();
        for cut in 0..bytes.len() {
            let _ = MachineRecord::from_bytes(&bytes[..cut]);
        }
        assert_eq!(MachineRecord::from_bytes(&[]), None);
        assert!(!alloc::format!("{record:?}").contains("SECRETCRED"));
    }

    #[test]
    fn labels_and_sizes() {
        assert_eq!(clean_label("  MicroStation  "), "MicroStation");
        assert_eq!(clean_label(" \n"), "this computer");
        assert_eq!(clean_label(&"é".repeat(150)).chars().count(), 100);
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(4 * 1024 * 1024), "4.0 MiB");
        assert_eq!(human_size(1536), "1.5 KiB");
        assert_eq!(Permission::parse("always"), Some(Permission::Always));
        assert_eq!(Permission::parse("x"), None);
    }
}
