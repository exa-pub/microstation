//! The broker: one future ([`Broker::run`]) that keeps the station registered and online and
//! serves the agent's requests through a [`Station`].
//!
//! Inside, six cooperating loops share one piece of state behind a `RefCell` (never borrowed
//! across an await) and one [`Event`] that says "state changed":
//!
//! * credential: privacy check, registration, credential issue, renewal and re-issue;
//! * watch: the long-lived stream with its watchdogs and reconnect rules;
//! * poll: fetches queued requests, stream-parses them, admits them, stages uploads;
//! * worker: serves one request at a time (permission gate, then the station);
//! * submit: sends response frames in batches, with the retry rules for closing frames;
//! * keep-alive: `messages_accepted` frames for requests that have nothing else to say.
//!
//! One file per reason to change: `cred`, `watch`, `intake` (poll and admission), `serve` (the
//! worker, shell commands) with `files`, `outbox` (submit and keep-alive); here the shared
//! state, the public API and the wind-down.
//!
//! Unary calls go through the session's pool, i.e. strictly one after another on one
//! connection, except while that connection is stuck in a long transfer.

use alloc::collections::VecDeque;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::{RefCell, RefMut};
use core::convert::Infallible;

use embassy_futures::join::{join, join5};
use embassy_futures::select::{select, Either};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use grokpb::aiserver::v1 as pb;
use grokpb::aiserver::v1::watch_grok_bot_user_computer_requests_event::Event as WatchEvent;
use grokpb::connect::Code;
use grokpb::{type_names, Message};

use super::exec::{self, AbortReason, ExecCall, Sandbox, TimeoutBehavior, TreeNode, Utf8Stream};
use super::poll::{walk_poll, AuthFlags, Incoming, IncomingKind, PollHandler, PollLimits};
use super::{
    clean_label, frames, human_size, BackgroundRequest, BrokerConfig, BrokerEvent, BrokerEvents,
    BrokerStatus, CachedCredential, Decision, DirSink, DownloadSource, FileError, MachineRecord,
    MachineStore, OnTimeout, Permission, PermissionPrompt, PermissionRequest, ReadRequest,
    RequestKind, ShellOutcome, ShellOutput, ShellRequest, Station, TextSink, UploadSink,
};
use crate::connect::{self, Auth, CallMeta, CallOpts};
use crate::error::{Error, Result};
use crate::http::{BodyWrite, ConnRole, Connector, HttpConn, RequestBody};
use crate::json::{self, Scalar};
use crate::pbstream::{len_field_size, put_str, put_tag, put_varint};
use crate::session::{Session, TokenStore};
use crate::sync::Event;

mod cred;
mod files;
mod intake;
mod outbox;
mod serve;
mod watch;

use outbox::SubmitBody;

type Rid = Rc<str>;

/// Which kind of frame closes a request (decides the form of a refusal and the retry budget).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    /// exec, URL transfers and frames without payload: a `control` throw.
    Exec,
    /// upload, download, discovery: `file_error`.
    File,
    Messages {
        draft_card: bool,
    },
    LocalTool,
    Mcp,
}

impl Family {
    fn budget(self) -> usize {
        match self {
            Family::Exec => 0,
            Family::File => 1,
            Family::Messages { .. } | Family::LocalTool => 2,
            Family::Mcp => 3,
        }
    }
}

struct OutFrame {
    rid: Rid,
    bytes: Vec<u8>,
    /// Ends its request.
    closing: bool,
    family: Family,
    /// A `file` data frame of a download.
    file: bool,
    /// The only frame of its file (`seq` 0 and `last`): worth retrying like any closing frame.
    single: bool,
}

#[derive(Clone)]
struct Cred {
    value: Rc<str>,
    expires_at_ms: u64,
    /// When to renew (Unix ms).
    renew_at_ms: u64,
    server_authoritative: bool,
    /// A Watch stream connected with it.
    proven: bool,
}

enum Staged<U> {
    Ready(U),
    Failed(String),
}

enum Work<U> {
    Exec(ExecCall),
    /// The exec JSON could not be used; the text goes into a throw.
    ExecInvalid(String),
    Upload {
        path: String,
        size: u64,
        staged: Staged<U>,
    },
    Download {
        path: String,
    },
    Discover,
}

struct Pending<U> {
    rid: Rid,
    work: Work<U>,
    auth: AuthFlags,
    /// `server_authoritative` of the credential the request arrived under.
    server_mode: bool,
}

/// A request the server is still owed an answer for (keep-alive bookkeeping).
struct Open {
    rid: Rid,
    since: Instant,
    /// When the server last accepted a frame of it.
    heard: Option<Instant>,
    running: bool,
}

struct Running {
    rid: Rid,
    family: Family,
    cancelled: bool,
    /// A file chunk of this download was lost; the request is already closed with an error.
    broken: bool,
}

struct State<U> {
    status: BrokerStatus,
    cred: Option<Cred>,
    /// The credential was rejected (or is missing): the credential loop must act.
    cred_wanted: bool,
    /// Rejections of credentials that never connected count as failed issues.
    unproven_rejections: u32,
    had_cred: bool,
    standing: Permission,
    /// The permission was changed locally and should be pushed to the server.
    permission_dirty: bool,
    /// Bumped when the hello changes (standing): the Watch stream is replaced.
    hello_gen: u32,
    /// Bumped when the network is suspect: the poll in flight is abandoned.
    net_gen: u32,
    poll_wanted: bool,
    acks: Vec<String>,
    seen: VecDeque<u64>,
    waiting: VecDeque<Pending<U>>,
    running: Option<Running>,
    open: Vec<Open>,
    outbox: VecDeque<OutFrame>,
    outbox_bytes: usize,
    inflight_bytes: usize,
    /// A file chunk is in the Submit in flight.
    file_inflight: bool,
    exec_counter: u32,
    serve_counter: u32,
    shutdown: bool,
    fatal: Option<Error>,
}

struct Backoff {
    first: Duration,
    cap: Duration,
    next: Duration,
}

impl Backoff {
    fn new((first, cap): (Duration, Duration)) -> Self {
        Self {
            first,
            cap,
            next: first,
        }
    }

    fn next(&mut self) -> Duration {
        let now = self.next;
        self.next = (self.next * 2).min(self.cap);
        now
    }

    fn reset(&mut self) {
        self.next = self.first;
    }
}

/// Keeps the station registered and serves requests. See the module documentation.
pub struct Broker<'a, C: Connector, T: TokenStore, M: MachineStore, S: Station, P: PermissionPrompt>
{
    session: &'a Session<'a, C, T>,
    machines: &'a M,
    station: &'a S,
    prompt: &'a P,
    events: &'a dyn BrokerEvents,
    cfg: BrokerConfig,
    machine_id: String,
    presence_token: String,
    st: RefCell<State<S::Upload>>,
    changed: Event,
}

impl<'a, C: Connector, T: TokenStore, M: MachineStore, S: Station, P: PermissionPrompt>
    Broker<'a, C, T, M, S, P>
{
    /// Creates the broker; nothing happens until [`Broker::run`] is polled. The machine id is
    /// the session's.
    pub fn new(
        session: &'a Session<'a, C, T>,
        machines: &'a M,
        station: &'a S,
        prompt: &'a P,
        events: &'a dyn BrokerEvents,
        mut cfg: BrokerConfig,
    ) -> Self {
        cfg.label = clean_label(&cfg.label);
        cfg.output_piece = cfg.output_piece.clamp(64, 16 * 1024);
        cfg.poll_limit = cfg.poll_limit.max(1);
        cfg.download_chunk = cfg.download_chunk.clamp(256, 1024 * 1024);
        let standing = cfg.permission;
        Self {
            session,
            machines,
            station,
            prompt,
            events,
            machine_id: session.machine_id(),
            presence_token: crate::session::uuid_v4(session.rng()),
            cfg,
            st: RefCell::new(State {
                status: BrokerStatus::Starting,
                cred: None,
                cred_wanted: true,
                unproven_rejections: 0,
                had_cred: false,
                standing,
                permission_dirty: false,
                hello_gen: 0,
                net_gen: 0,
                poll_wanted: false,
                acks: Vec::new(),
                seen: VecDeque::new(),
                waiting: VecDeque::new(),
                running: None,
                open: Vec::new(),
                outbox: VecDeque::new(),
                outbox_bytes: 0,
                inflight_bytes: 0,
                file_inflight: false,
                exec_counter: 0,
                serve_counter: 0,
                shutdown: false,
                fatal: None,
            }),
            changed: Event::new(),
        }
    }

    // --- control surface ------------------------------------------------------------------------

    pub fn status(&self) -> BrokerStatus {
        self.st.borrow().status
    }

    /// The standing permission in effect.
    pub fn permission(&self) -> Permission {
        self.st.borrow().standing
    }

    /// Changes the standing permission: the Watch stream is replaced with a new hello and the
    /// setting is pushed to the server (which is what counts under a server-authoritative
    /// credential).
    pub fn set_permission(&self, permission: Permission) {
        {
            let mut st = self.st();
            if st.standing == permission {
                return;
            }
            st.standing = permission;
            st.permission_dirty = true;
            st.hello_gen = st.hello_gen.wrapping_add(1);
        }
        self.events
            .event(BrokerEvent::PermissionChanged(permission));
        self.changed.notify();
    }

    /// Asks [`Broker::run`] to shut down in order (withdraw presence, answer what waits, final
    /// Submit) and return.
    pub fn shutdown(&self) {
        self.st().shutdown = true;
        self.changed.notify();
    }

    /// Expiry (Unix ms) of the computer credential in use, if one is held.
    pub fn credential_expires_at_ms(&self) -> Option<u64> {
        self.st.borrow().cred.as_ref().map(|c| c.expires_at_ms)
    }

    /// Requests waiting to be served plus the one running.
    pub fn pending_requests(&self) -> usize {
        let st = self.st.borrow();
        st.waiting.len() + usize::from(st.running.is_some())
    }

    /// Response frames not yet accepted by the server (bytes).
    pub fn outbox_bytes(&self) -> usize {
        let st = self.st.borrow();
        st.outbox_bytes + st.inflight_bytes
    }

    // --- small helpers --------------------------------------------------------------------------

    fn st(&self) -> RefMut<'_, State<S::Upload>> {
        self.st.borrow_mut()
    }

    fn emit(&self, event: BrokerEvent) {
        self.events.event(event);
    }

    fn now_ms(&self) -> u64 {
        self.session.time().now_ms_or_zero()
    }

    fn rand(&self) -> u32 {
        let mut b = [0u8; 4];
        self.session.rng().fill(&mut b);
        u32::from_le_bytes(b)
    }

    fn timing(&self) -> &super::Timing {
        &self.cfg.timing
    }

    fn fail(&self, error: Error) {
        log::error!("the computer channel stops: {error}");
        let mut st = self.st();
        if st.fatal.is_none() {
            st.fatal = Some(error);
        }
        drop(st);
        self.changed.notify();
    }

    fn open_request(&self, rid: &Rid) {
        let mut st = self.st();
        if !st.open.iter().any(|o| o.rid == *rid) {
            st.open.push(Open {
                rid: rid.clone(),
                since: Instant::now(),
                heard: None,
                running: false,
            });
        }
    }

    fn close_request(&self, rid: &str) {
        self.st().open.retain(|o| &*o.rid != rid);
    }

    fn is_known(&self, rid: &str) -> bool {
        let st = self.st.borrow();
        st.waiting.iter().any(|p| &*p.rid == rid)
            || st.running.as_ref().is_some_and(|r| &*r.rid == rid)
    }

    fn is_full(&self) -> bool {
        let st = self.st.borrow();
        st.running.is_some() && st.waiting.len() >= self.cfg.max_waiting
    }

    /// Runs the computer channel until [`Broker::shutdown`] is called (`Ok`) or something makes
    /// serving impossible: the session is gone ([`Error::NotLoggedIn`],
    /// [`Error::SessionRevoked`]) or the user removed the computer ([`Error::ComputerRemoved`]).
    /// Everything else is retried inside.
    pub async fn run(&self) -> Result<()> {
        let loops = join5(
            self.credential_loop(),
            self.watch_loop(),
            self.poll_loop(),
            self.submit_loop(),
            join(self.keepalive_loop(), self.worker_loop()),
        );
        let stop = self.changed.until(|| {
            let st = self.st.borrow();
            st.fatal.clone().map(Err).or(st.shutdown.then_some(Ok(())))
        });
        let reason = match select(loops, stop).await {
            Either::First(_) => Ok(()),
            Either::Second(reason) => reason,
        };
        // The loops are gone: the Watch stream is closed and nothing new starts.
        let interrupted = self.st().running.take();
        if let Some(running) = interrupted {
            // Its future is gone with the loops; the agent is told that the work was cut short.
            log::info!("request {} was running at shutdown", running.rid);
            if reason.is_ok() {
                self.push_now(self.refusal(&running.rid, running.family, frames::STOPPED));
            }
        }
        let budget = self.timing().shutdown_submit + self.timing().shutdown_step * 2;
        if with_timeout(budget, self.wind_down(reason.is_ok()))
            .await
            .is_err()
        {
            log::warn!("shutdown ran out of time");
        }
        self.st().status = BrokerStatus::Stopped;
        self.emit(BrokerEvent::Stopped);
        reason
    }

    async fn wind_down(&self, orderly: bool) {
        let Some(cred) = self.cred() else { return };
        let step = self.timing().shutdown_step;
        if orderly {
            // Presence first, so the computer shows offline at once.
            let withdraw = pb::WithdrawGrokBotUserComputerPresenceRequest {
                machine_id: self.machine_id.clone(),
                credential: cred.value.to_string(),
                presence_token: self.presence_token.clone(),
            };
            let _ = self
                .computer_call::<_, pb::WithdrawGrokBotUserComputerPresenceResponse>(
                    pb::grok_bot_service::WITHDRAW_GROK_BOT_USER_COMPUTER_PRESENCE,
                    &withdraw,
                    step,
                )
                .await;
            // One last poll delivers the pending acknowledgements; what it returns is neither
            // run nor acknowledged (the server queues it again).
            let acks = core::mem::take(&mut self.st().acks);
            if !acks.is_empty() {
                let poll = pb::PollGrokBotUserComputerRequestsRequest {
                    machine_id: self.machine_id.clone(),
                    credential: cred.value.to_string(),
                    ack_ids: acks,
                    limit: 1,
                };
                let mut lease = self.session.pool().acquire().await;
                let opts = CallOpts {
                    timeout: Some(step),
                    ..CallOpts::default()
                };
                let body = poll.encode_to_vec();
                let opened = self
                    .session
                    .rpc()
                    .open_unary(
                        &mut lease,
                        &Auth::Computer,
                        pb::grok_bot_service::POLL_GROK_BOT_USER_COMPUTER_REQUESTS,
                        &mut body.as_slice(),
                        &opts,
                        &mut CallMeta::default(),
                    )
                    .await;
                if opened.is_ok() {
                    // Whatever comes back is dropped unread.
                    lease.close();
                }
            }
        }
        // Everything that waited is told why it will not run.
        let waiting: Vec<Pending<S::Upload>> = self.st().waiting.drain(..).collect();
        for pending in waiting {
            let family = work_family(&pending.work);
            if let Work::Upload {
                staged: Staged::Ready(sink),
                ..
            } = pending.work
            {
                sink.abort().await;
            }
            self.push_now(self.refusal(&pending.rid, family, frames::STOPPED));
        }
        let frames: Vec<OutFrame> = {
            let mut st = self.st();
            st.outbox_bytes = 0;
            st.outbox.drain(..).collect()
        };
        if !frames.is_empty() {
            let body = SubmitBody::new(
                &self.machine_id,
                &cred.value,
                frames.iter().map(|f| f.bytes.as_slice()).collect(),
            );
            let _ = self.submit(body, self.timing().shutdown_submit).await;
        }
    }

    /// A unary call of the computer channel (header profile A).
    async fn computer_call<Req: Message, Resp: Message + Default>(
        &self,
        path: &str,
        req: &Req,
        timeout: Duration,
    ) -> Result<Resp> {
        let mut lease = self.session.pool().acquire().await;
        let opts = CallOpts {
            timeout: Some(timeout),
            ..CallOpts::default()
        };
        self.session
            .rpc()
            .unary(
                &mut lease,
                &Auth::Computer,
                path,
                req,
                &opts,
                &mut CallMeta::default(),
            )
            .await
    }
}

fn work_family<U>(work: &Work<U>) -> Family {
    match work {
        Work::Exec(_) | Work::ExecInvalid(_) => Family::Exec,
        Work::Upload { .. } | Work::Download { .. } | Work::Discover => Family::File,
    }
}

fn describe<U>(work: &Work<U>) -> (RequestKind, String) {
    match work {
        Work::Exec(ExecCall::Shell(a)) => (
            RequestKind::Shell,
            format!("Run {:?} in {:?}", a.command, a.working_directory),
        ),
        Work::Exec(ExecCall::Background(a)) => (
            RequestKind::BackgroundShell,
            format!(
                "Run background {:?} in {:?}",
                a.command, a.working_directory
            ),
        ),
        Work::Exec(ExecCall::Read(a)) => (RequestKind::Read, format!("Read {:?}", a.path)),
        Work::Exec(ExecCall::Ls(a)) => (RequestKind::List, format!("List {:?}", a.path)),
        Work::Exec(ExecCall::Unsupported(case)) => {
            (RequestKind::Other, format!("Unsupported request {case}"))
        }
        Work::ExecInvalid(_) => (RequestKind::Other, "Malformed request".into()),
        Work::Upload { path, size, .. } => (
            RequestKind::Upload,
            format!("Write {:?} ({})", path, human_size(*size)),
        ),
        Work::Download { path } => (RequestKind::Download, format!("Read {path:?}")),
        Work::Discover => (RequestKind::Other, "Read AI tool setup".into()),
    }
}

/// The sentence the agent reads when a file operation fails.
fn file_error_text(e: &FileError, path: &str) -> String {
    match e {
        FileError::OutsideRoot => {
            format!("Path is outside the allowed local-exec root and was refused: {path}")
        }
        FileError::NotFound => format!("No such file or directory: {path}"),
        FileError::PermissionDenied => format!("Permission denied: {path}"),
        FileError::Invalid(reason) => format!("{reason}: {path}"),
        FileError::Other(text) => text.clone(),
    }
}
