//! What the controllers share: [`Conversations`]' state, the memory of the voice features,
//! the queues to the controllers and the outputs to the station, and helpers.

use alloc::collections::VecDeque;
use core::cell::{Cell, RefCell};
use core::convert::Infallible;

use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::Channel;
use grokclient::http::Connector;
use grokclient::session::{Session, TokenStore};
use grokclient::Error;
use uimodel::{LoadFail, Model};

use crate::cmds::{ChatCmd, ListCmd, VoiceCmd};
use crate::config::Config;
use crate::platform::{Outbox, Output, Platform, ServiceEvent};
use crate::roster::Roster;
use crate::sync::Notify;

/// Outputs waiting for the station; producers wait while it is full.
const OUT_QUEUE: usize = 24;

/// Caller-supplied memory of the voice features. All of it may live in PSRAM; it is used by
/// one dictation or one call at a time, and by nothing in between (see [`MemPool`]; which
/// buffers a dictation and a call read: [`MemUse`]).
pub struct Mem<'m> {
    /// Socket reads of a dictation or a call: 2 kB.
    pub rx: &'m mut [u8],
    /// Staging buffer for everything sent. It must hold the whole `session.update` of a call,
    /// which for an app-run call contains the bot's prompt and tools: about 30 kB for a real
    /// bot, so 48 kB is a safe size (4 kB is enough for dictation and for server-run calls).
    pub tx: &'m mut [u8],
    /// Captions, user transcripts and a tool call's arguments are handed out in pieces of at
    /// most this size: `grokvoice::call::CALL_HOLD` (16 kB) for app-run calls' tools; longer
    /// arguments are refused with an error.
    pub hold: &'m mut [u8],
    /// Dictation audio, the vector's capacity: the whole recording, 32 kB per second — its
    /// size is the longest dictation (a full buffer ends the recording, which is then
    /// recognised); its spare capacity is written for the first time as the recording arrives
    /// (`grokvoice::dictation::Grow`: a large buffer need not be zeroed before a dictation).
    pub audio: &'m mut alloc::vec::Vec<u8>,
    /// Jitter buffer of a call, in samples at the speaker rate (24 000 per second): the
    /// vector's capacity (its spare capacity is written for the first time as the audio
    /// arrives, `audiokit::playout::Grow`: a large buffer need not be zeroed before a call).
    /// While it is full the call does not read from the network, so give it 5–10 s.
    pub playout: &'m mut alloc::vec::Vec<i16>,
}

/// What the memory of a [`MemPool`] is taken for. The two uses read different buffers of a
/// [`Mem`]; the ones a use does not read may be empty slices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemUse {
    /// A dictation: `rx`, `tx` (4 kB is enough) and `audio` (the recording, 32 kB per
    /// second). `hold` and `playout` are not touched and may be empty.
    Dictation,
    /// A call: `rx`, `tx` (the whole `session.update`: 48 kB), `hold` and `playout`. `audio`
    /// is not touched and may be empty.
    Call,
}

/// Where the memory of the voice features comes from. It is only needed while a dictation or
/// a call runs: a station that is short of memory hands it out on demand — and only the
/// buffers of the use at hand ([`MemUse`]): a call's playout buffer and a dictation's
/// recording buffer never have to exist together.
///
/// A [`Mem`] is its own pool: buffers that live as long as the station, the same for both
/// uses.
pub trait MemPool {
    /// A dictation or a call begins: the buffers `what` reads, for its length. Not called
    /// again before [`MemPool::give_back`].
    fn take(&mut self, what: MemUse) -> Mem<'_>;

    /// The dictation or the call that took the buffers has ended (the borrow of
    /// [`MemPool::take`] is over): they may be freed.
    fn give_back(&mut self) {}
}

impl MemPool for Mem<'_> {
    fn take(&mut self, _what: MemUse) -> Mem<'_> {
        Mem {
            rx: &mut *self.rx,
            tx: &mut *self.tx,
            hold: &mut *self.hold,
            audio: &mut *self.audio,
            playout: &mut *self.playout,
        }
    }
}

/// The conversation features of the station: bots list, chats, dictation and voice calls.
///
/// ```text
///     Action ──▶ action() ─┐                        ┌─▶ Outbox::try_send(Output::Ui(Model))
///                          ├─ run(): five actors ───┤
/// set_online(), reset() ───┘   (one executor)       └─▶ Outbox::try_send(Output::Service(..))
/// ```
///
/// Everything here is single-threaded: call the methods from the executor that polls
/// [`Conversations::run`].
pub struct Conversations<'s, 'a, C: Connector, T: TokenStore, P: Platform> {
    pub(crate) session: &'s Session<'a, C, T>,
    pub(crate) p: &'s P,
    pub(crate) cfg: Config,
    pub(crate) roster: RefCell<Roster>,
    /// The roster's content changed (statuses, bots, pictures wanted).
    pub(crate) roster_changed: Notify,
    pub(crate) list_cmds: Channel<NoopRawMutex, ListCmd, 8>,
    pub(crate) chat_cmds: Channel<NoopRawMutex, ChatCmd, 8>,
    pub(crate) voice_cmds: Channel<NoopRawMutex, VoiceCmd, 8>,
    /// Commands in `chat_cmds` that make whatever the chat actor is doing pointless.
    pub(crate) superseding: Cell<u32>,
    pub(crate) superseded: Notify,
    /// Online state, call state or sign-in state changed.
    pub(crate) state_changed: Notify,
    pub(crate) online: Cell<bool>,
    pub(crate) in_call: Cell<bool>,
    pub(crate) idle: Cell<bool>,
    pub(crate) reachable: Cell<Option<bool>>,
    pub(crate) needs_login: Cell<bool>,
    pub(crate) outq: RefCell<VecDeque<Output>>,
    pub(crate) out_changed: Notify,
}

impl<'s, 'a, C: Connector, T: TokenStore, P: Platform> Conversations<'s, 'a, C, T, P> {
    // --- inputs ---------------------------------------------------------------------------

    pub(crate) fn list(&self, cmd: ListCmd) {
        if self.list_cmds.try_send(cmd).is_err() {
            log::warn!("convo: list command dropped (queue full)");
        }
    }

    pub(crate) fn chat(&self, cmd: ChatCmd) {
        let supersedes = cmd.supersedes();
        if supersedes {
            self.superseding.set(self.superseding.get() + 1);
            self.superseded.notify();
        }
        if let Err(embassy_sync::channel::TrySendError::Full(cmd)) = self.chat_cmds.try_send(cmd) {
            if supersedes {
                // Whatever is queued is void anyway.
                self.chat_cmds.clear();
                self.superseding.set(1);
                let _ = self.chat_cmds.try_send(cmd);
            } else {
                log::warn!("convo: chat command dropped (queue full)");
            }
        }
    }

    pub(crate) fn voice(&self, cmd: VoiceCmd) {
        if self.voice_cmds.try_send(cmd).is_err() {
            log::warn!("convo: voice command dropped (queue full)");
        }
    }

    pub(crate) fn request_list(&self, cmd: ListCmd) {
        self.list(cmd)
    }

    // --- outputs --------------------------------------------------------------------------

    /// Queues an output for the station, in order; waits while the queue is full.
    pub(crate) async fn emit(&self, out: Output) {
        self.out_changed
            .until(|| (self.outq.borrow().len() < OUT_QUEUE).then_some(()))
            .await;
        self.outq.borrow_mut().push_back(out);
        self.out_changed.notify();
    }

    pub(crate) async fn ui(&self, model: Model) {
        self.emit(Output::Ui(model)).await
    }

    pub(crate) async fn service(&self, event: ServiceEvent) {
        self.emit(Output::Service(event)).await
    }

    /// The one place that talks to the station's outbox, so that outputs keep their order.
    pub(crate) async fn out_actor(&self) -> Infallible {
        loop {
            let next = self.outq.borrow_mut().pop_front();
            match next {
                Some(out) => match self.p.out().try_send(out) {
                    Ok(()) => self.out_changed.notify(),
                    Err(out) => {
                        self.outq.borrow_mut().push_front(out);
                        self.p.out().ready().await;
                    }
                },
                None => {
                    self.out_changed
                        .until(|| (!self.outq.borrow().is_empty()).then_some(()))
                        .await
                }
            }
        }
    }

    // --- shared state ---------------------------------------------------------------------

    /// Network use is allowed right now: online and signed in.
    pub(crate) fn usable(&self) -> bool {
        self.online.get() && self.session.is_signed_in()
    }

    pub(crate) fn now_ms(&self) -> Option<u64> {
        use crate::platform::Clock as _;
        self.p.clock().unix_ms()
    }

    pub(crate) fn set_reachable(&self, ok: bool) {
        if self.reachable.replace(Some(ok)) != Some(ok) {
            self.outq
                .borrow_mut()
                .push_back(Output::Service(ServiceEvent::Reachable(ok)));
            self.out_changed.notify();
        }
    }

    /// The session cannot be used any more: the station is told once (until
    /// [`Conversations::reset`]).
    pub(crate) fn session_lost(&self) {
        if !self.needs_login.replace(true) {
            self.outq
                .borrow_mut()
                .push_back(Output::Service(ServiceEvent::NeedsLogin));
            self.out_changed.notify();
        }
    }

    /// Notes the outcome of a backend request: reachability for the status bar, and a lost
    /// session.
    pub(crate) fn note<V>(&self, result: &Result<V, Error>) {
        match result {
            Ok(_) => self.set_reachable(true),
            Err(e) if e.needs_login() => self.session_lost(),
            Err(Error::Connect | Error::Io | Error::Timeout) => self.set_reachable(false),
            Err(_) => {}
        }
    }
}

/// How a failed request reads on a list or chat screen.
pub(crate) fn load_fail(e: &Error) -> LoadFail {
    use grokclient::Code;
    match e {
        Error::Connect | Error::Io => LoadFail::Offline,
        Error::Timeout => LoadFail::Timeout,
        Error::NotLoggedIn | Error::SessionRevoked => LoadFail::Unauthorized,
        Error::Rpc(rpc) => match rpc.code {
            Code::Unauthenticated | Code::PermissionDenied => LoadFail::Unauthorized,
            Code::DeadlineExceeded => LoadFail::Timeout,
            Code::Unavailable => LoadFail::Offline,
            _ => LoadFail::Server,
        },
        _ => LoadFail::Server,
    }
}
