//! What the station is asked to say: the queue of requests, the chain of replies to a spoken
//! message, and the shell's `say`. The worker that speaks them is `crate::voice::speech`.

use alloc::collections::VecDeque;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use core::cell::{Cell, RefCell};
use core::fmt;

use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant};
use grokvoice::connect::RpcError;
use grokvoice::tts::{TtsError, MAX_TEXT_CHARS};
use shell::{EnvError, EnvResult};

use super::Hub;
use crate::config::REPLY_QUIET;
use crate::platform::Platform;

/// Requests that wait behind the one being spoken.
const QUEUE_LEN: usize = 2;
/// Replies that wait in the chain while another is spoken (one more: the oldest goes).
const CHAIN_WAITING: usize = 4;

// ------------------------------------------------------------------------------------------
// The queue

/// Who asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// The shell's `say`: somebody waits for the result.
    Say,
    /// A bot's reply to a spoken message: nobody waits.
    Reply,
}

/// What became of a request that was offered to the queue.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pushed<T> {
    Queued,
    /// Queued; this older spoken reply made room for it.
    Replaced(T),
    /// No room (given back).
    Refused(T),
}

/// The requests waiting for their turn, oldest first. Bounded: when it is full the oldest
/// spoken reply goes (a newer one, or a `say`, is worth more than a reply that is late
/// already); with nothing but `say`s waiting the newcomer is refused.
pub(crate) struct Queue<T> {
    items: VecDeque<(Kind, T)>,
    cap: usize,
}

impl<T> Queue<T> {
    pub fn new(cap: usize) -> Self {
        Self {
            items: VecDeque::new(),
            cap,
        }
    }

    pub fn push(&mut self, kind: Kind, item: T) -> Pushed<T> {
        if self.items.len() < self.cap {
            self.items.push_back((kind, item));
            return Pushed::Queued;
        }
        let oldest_reply = self.items.iter().position(|(k, _)| *k == Kind::Reply);
        match oldest_reply.and_then(|i| self.items.remove(i)) {
            Some((_, old)) => {
                self.items.push_back((kind, item));
                Pushed::Replaced(old)
            }
            None => Pushed::Refused(item),
        }
    }

    pub fn pop(&mut self) -> Option<(Kind, T)> {
        self.items.pop_front()
    }

    /// Keep the requests `keep` wants (the others were withdrawn).
    pub fn retain(&mut self, mut keep: impl FnMut(&T) -> bool) {
        self.items.retain(|(_, item)| keep(item));
    }
}

// ------------------------------------------------------------------------------------------
// Why the station does not speak (any more)

/// The end of a request that was not spoken to its end. The text is what `say` prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Stop {
    /// A call has the audio devices.
    InCall,
    /// A dictation has them.
    Dictation,
    /// Something else plays or records, or too much is waiting to be said.
    Busy,
    /// A call or a dictation began while the station spoke.
    Interrupted(&'static str),
    NotSignedIn,
    Offline,
    Timeout,
    /// The account's plan has no speech synthesis.
    Denied,
    /// The service answered with an error, or with something that is not the protocol.
    Service(String),
    /// A clip this firmware cannot decode.
    Format,
    Speaker,
    Memory,
    /// Whoever asked does not wait any more.
    Cancelled,
    /// The user touched the screen or pressed a key (a spoken reply).
    Pressed,
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Stop::InCall => "the station is in a call",
            Stop::Dictation => "the station is taking a dictation",
            Stop::Busy => "the speaker is busy",
            Stop::Interrupted(by) => return write!(f, "stopped: {by} began"),
            Stop::NotSignedIn => "not signed in",
            Stop::Offline => "the speech service cannot be reached",
            Stop::Timeout => "the speech service did not answer in time",
            Stop::Denied => "speech synthesis is not available for this account",
            Stop::Service(what) => return write!(f, "the speech service failed ({what})"),
            Stop::Format => "the speech service sent audio this firmware cannot play",
            Stop::Speaker => "the speaker failed",
            Stop::Memory => "not enough memory",
            Stop::Cancelled => "cancelled",
            Stop::Pressed => "stopped by the user",
        })
    }
}

impl From<TtsError> for Stop {
    fn from(e: TtsError) -> Self {
        match e {
            TtsError::NotAvailable => Stop::Denied,
            TtsError::Rpc(RpcError::Connect) => Stop::Offline,
            TtsError::Rpc(RpcError::Timeout) => Stop::Timeout,
            TtsError::Rpc(e) if e.is_unauthenticated() => Stop::NotSignedIn,
            TtsError::Clip(_) | TtsError::UnsupportedRate(_) => Stop::Format,
            other => Stop::Service(other.to_string()),
        }
    }
}

/// A call or a dictation wants or has the audio devices.
pub(crate) fn voice_first<P: Platform>(hub: &Hub<P>) -> Option<Stop> {
    if hub.in_call.get() {
        Some(Stop::InCall)
    } else if hub.voice_busy() {
        Some(Stop::Dictation)
    } else {
        None
    }
}

// ------------------------------------------------------------------------------------------
// Asking

pub(crate) struct Job {
    pub kind: Kind,
    pub text: String,
    /// Nobody waits for it any more.
    pub cancelled: Cell<bool>,
    pub done: Signal<NoopRawMutex, Result<(), Stop>>,
}

/// The replies to one spoken message (see the module's documentation).
struct Chain {
    bot: u32,
    /// The reply queued or being spoken.
    current: Option<Rc<Job>>,
    /// Replies that came while another was spoken, oldest first.
    waiting: VecDeque<String>,
    /// The chain ends then, unless a reply comes first: the last reply has been spoken.
    /// `None` while one is spoken, and while the first is awaited (the conversations give up
    /// on that by themselves).
    ends: Option<Instant>,
}

/// The station's speech requests: who asks puts them here, the worker takes them out.
/// (In the hub, because both the shell's environment and the conversations' outbox ask.)
pub(crate) struct SpeechPort {
    pub queue: RefCell<Queue<Rc<Job>>>,
    /// The replies to the last spoken message, while they may come.
    chain: RefCell<Option<Chain>>,
    /// [`REPLY_QUIET`], or what the configuration says.
    pub quiet: Cell<Duration>,
    /// Something was queued, or the chain changed.
    pub poke: Signal<NoopRawMutex, ()>,
}

impl SpeechPort {
    pub fn new() -> Self {
        Self {
            queue: RefCell::new(Queue::new(QUEUE_LEN)),
            chain: RefCell::new(None),
            quiet: Cell::new(REPLY_QUIET),
            poke: Signal::new(),
        }
    }

    pub fn push(&self, kind: Kind, text: String) -> Result<Rc<Job>, Stop> {
        let job = Rc::new(Job {
            kind,
            text,
            cancelled: Cell::new(false),
            done: Signal::new(),
        });
        let pushed = self.queue.borrow_mut().push(kind, job.clone());
        match pushed {
            Pushed::Queued => {}
            Pushed::Replaced(old) => {
                log::info!("speech: an older reply was dropped (the queue is full)");
                old.done.signal(Err(Stop::Busy));
                self.chain_done(&old, Instant::now());
            }
            Pushed::Refused(_) => return Err(Stop::Busy),
        }
        self.poke.signal(());
        Ok(job)
    }

    // --- the chain (the worker and the conversations' outbox use these; pure for the tests)

    /// A new spoken message to `bot` was sent: its replies are wanted. Ends the chain before
    /// (see [`Self::chain_end`]) and returns its bot.
    pub fn chain_start(&self, bot: u32) -> Option<u32> {
        let old = self.chain_end();
        *self.chain.borrow_mut() = Some(Chain {
            bot,
            current: None,
            waiting: VecDeque::new(),
            ends: None,
        });
        self.poke.signal(());
        old
    }

    /// No more replies: the one being spoken stops, those waiting are dropped. Returns the
    /// bot of the chain that ended.
    pub fn chain_end(&self) -> Option<u32> {
        let chain = self.chain.borrow_mut().take()?;
        if let Some(job) = chain.current {
            job.cancelled.set(true);
            self.queue.borrow_mut().retain(|j| !Rc::ptr_eq(j, &job));
        }
        self.poke.signal(());
        Some(chain.bot)
    }

    /// Are the replies of `bot` wanted (now)?
    pub fn chain_wants(&self, bot: u32, now: Instant) -> bool {
        self.chain
            .borrow()
            .as_ref()
            .is_some_and(|c| c.bot == bot && c.ends.is_none_or(|at| at > now))
    }

    /// A reply of the chain's bot: spoken now, or when those before it have been.
    pub fn chain_offer(&self, text: String, now: Instant) {
        let speak = {
            let mut chain = self.chain.borrow_mut();
            let Some(c) = chain.as_mut() else { return };
            c.ends = None;
            if c.current.is_some() {
                if c.waiting.len() == CHAIN_WAITING {
                    log::info!("speech: an older reply was dropped (too many wait)");
                    c.waiting.pop_front();
                }
                c.waiting.push_back(text);
                None
            } else {
                Some(text)
            }
        };
        if let Some(text) = speak {
            self.chain_speak(text, now);
        }
    }

    /// Queue `text` as the chain's current reply (not possible: as if it had been spoken).
    pub fn chain_speak(&self, text: String, now: Instant) {
        // (`push` may end the current reply, the chain must not be borrowed)
        let job = self.push(Kind::Reply, text).ok();
        let mut chain = self.chain.borrow_mut();
        if let Some(c) = chain.as_mut() {
            if job.is_none() {
                log::info!("speech: the reply is not spoken (too much is waiting to be said)");
                c.waiting.clear();
                c.ends = Some(now + self.quiet.get());
            }
            c.current = job;
        }
    }

    /// A reply was not spoken (a call, a dictation): as if it had been.
    pub fn chain_skipped(&self, now: Instant) {
        if let Some(c) = self.chain.borrow_mut().as_mut() {
            if c.current.is_none() && c.waiting.is_empty() {
                c.ends = Some(now + self.quiet.get());
            }
        }
    }

    /// Is `job` the reply the chain speaks?
    pub fn chain_current(&self, job: &Rc<Job>) -> bool {
        self.chain
            .borrow()
            .as_ref()
            .and_then(|c| c.current.as_ref())
            .is_some_and(|j| Rc::ptr_eq(j, job))
    }

    /// `job` has ended (spoken or not): the next reply, or the quiet that ends the chain.
    pub fn chain_done(&self, job: &Rc<Job>, now: Instant) {
        if !self.chain_current(job) {
            return;
        }
        let next = {
            let mut chain = self.chain.borrow_mut();
            let Some(c) = chain.as_mut() else { return };
            c.current = None;
            let next = c.waiting.pop_front();
            if next.is_none() {
                c.ends = Some(now + self.quiet.get());
            }
            next
        };
        if let Some(text) = next {
            self.chain_speak(text, now);
        }
    }

    /// When the chain ends if nothing more comes.
    pub fn chain_ends(&self) -> Option<Instant> {
        self.chain.borrow().as_ref().and_then(|c| c.ends)
    }
}

/// Withdraws a `say` whose caller went away.
struct Abandon<'a>(&'a SpeechPort, &'a Rc<Job>);

impl Drop for Abandon<'_> {
    fn drop(&mut self) {
        self.1.cancelled.set(true);
        self.0.queue.borrow_mut().retain(|j| !Rc::ptr_eq(j, self.1));
    }
}

/// The shell's `say`: speak `text` and return when it has been played. Cancel by dropping.
pub(crate) async fn say<P: Platform>(hub: &Hub<P>, text: &str) -> EnvResult<()> {
    if !hub.caps.audio.speaker {
        return Err(EnvError::unsupported());
    }
    let text = text.trim();
    let chars = text.chars().count();
    if chars == 0 {
        return Err(EnvError::new("nothing to say"));
    }
    if chars > MAX_TEXT_CHARS {
        return Err(EnvError(format!(
            "the text is too long ({chars} characters; the limit is {MAX_TEXT_CHARS})"
        )));
    }
    let refuse = |why: Stop| EnvError(why.to_string());
    // (refused now, not when its turn comes: the bot learns at once that a call is on)
    if let Some(why) = voice_first(hub) {
        return Err(refuse(why));
    }
    let job = hub.speech.push(Kind::Say, text.into()).map_err(refuse)?;
    let _abandon = Abandon(&hub.speech, &job);
    job.done.wait().await.map_err(refuse)
}

/// Speak `text` as a reply is spoken, outside any chain ([`crate::Hook::Speak`]).
#[cfg(feature = "hooks")]
pub(crate) fn reply<P: Platform>(hub: &Hub<P>, text: String) {
    let text: String = text.trim().chars().take(MAX_TEXT_CHARS).collect();
    if !text.is_empty() && hub.speech.push(Kind::Reply, text).is_err() {
        log::info!("speech: not spoken (too much is waiting to be said)");
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(q: &Queue<u32>) -> Vec<(Kind, u32)> {
        q.items.iter().copied().collect()
    }

    #[test]
    fn the_queue_is_bounded_and_older_replies_go_first() {
        use Kind::{Reply, Say};
        let mut q = Queue::new(2);
        assert_eq!(q.push(Reply, 1), Pushed::Queued);
        assert_eq!(q.push(Reply, 2), Pushed::Queued);
        // a third reply: the oldest one goes
        assert_eq!(q.push(Reply, 3), Pushed::Replaced(1));
        assert_eq!(kinds(&q), [(Reply, 2), (Reply, 3)]);
        // a `say` takes the place of the oldest reply, and keeps its turn behind the other
        assert_eq!(q.push(Say, 4), Pushed::Replaced(2));
        assert_eq!(kinds(&q), [(Reply, 3), (Say, 4)]);
        assert_eq!(q.push(Say, 5), Pushed::Replaced(3));
        assert_eq!(kinds(&q), [(Say, 4), (Say, 5)]);
        // nothing but `say`s waiting: nobody is dropped, the newcomer is refused
        assert_eq!(q.push(Say, 6), Pushed::Refused(6));
        assert_eq!(q.push(Reply, 7), Pushed::Refused(7));
        assert_eq!(kinds(&q), [(Say, 4), (Say, 5)]);
        // first in, first out
        assert_eq!(q.pop(), Some((Say, 4)));
        assert_eq!(q.push(Reply, 8), Pushed::Queued);
        assert_eq!(q.push(Reply, 9), Pushed::Replaced(8));
        assert_eq!(kinds(&q), [(Say, 5), (Reply, 9)]);
        // a withdrawn request leaves its place
        q.retain(|n| *n != 5);
        assert_eq!(
            (q.items.len(), q.pop(), q.pop()),
            (1, Some((Reply, 9)), None)
        );
    }

    #[test]
    fn the_port_tells_a_dropped_reply_and_refuses_a_say_too_many() {
        let port = SpeechPort::new();
        let first = port.push(Kind::Reply, "one".into()).unwrap();
        let second = port.push(Kind::Say, "two".into()).unwrap();
        let third = port.push(Kind::Say, "three".into()).unwrap();
        assert_eq!(first.done.try_take(), Some(Err(Stop::Busy)));
        assert!(!second.done.signaled() && !third.done.signaled());
        assert_eq!(
            port.push(Kind::Say, "four".into()).err(),
            Some(Stop::Busy)
        );
        // the caller of the second went away
        drop(Abandon(&port, &second));
        assert!(second.cancelled.get());
        let left: Vec<String> = port
            .queue
            .borrow()
            .items
            .iter()
            .map(|(_, j)| j.text.clone())
            .collect();
        assert_eq!(left, ["three"]);
    }

    /// What the worker would take next: its text.
    fn next(port: &SpeechPort) -> Option<Rc<Job>> {
        port.queue.borrow_mut().pop().map(|(_, job)| job)
    }

    #[test]
    fn the_replies_are_spoken_in_order_until_the_bot_is_silent() {
        assert_eq!(REPLY_QUIET, Duration::from_secs(30));
        let at = |s: u64| Instant::from_secs(1000 + s);
        let port = SpeechPort::new();
        assert!(!port.chain_wants(7, at(0)), "no spoken message yet");
        assert_eq!(port.chain_start(7), None);
        // the first reply comes at 0 s and is spoken for 3 s; the next one 5 s after the
        // first came
        assert!(port.chain_wants(7, at(0)) && !port.chain_wants(8, at(0)));
        port.chain_offer("Let me look.".into(), at(0));
        let first = next(&port).expect("spoken at once");
        assert_eq!(first.text, "Let me look.");
        assert!(port.chain_current(&first));
        assert_eq!(port.chain_ends(), None, "the bot is waited for");
        port.chain_done(&first, at(3));
        assert_eq!(port.chain_ends(), Some(at(33)));
        assert!(port.chain_wants(7, at(5)));
        port.chain_offer("It is sunny.".into(), at(5));
        assert_eq!(port.chain_ends(), None);
        let second = next(&port).expect("spoken");
        assert_eq!(second.text, "It is sunny.");
        port.chain_done(&second, at(8));
        assert_eq!(port.chain_ends(), Some(at(38)));
        // one 40 s later: the chain is over (the worker ends it at 38 s)
        assert!(port.chain_wants(7, at(37)));
        assert!(!port.chain_wants(7, at(48)));
        assert_eq!(port.chain_end(), Some(7));
        assert!(!port.chain_wants(7, at(48)) && next(&port).is_none());
    }

    #[test]
    fn replies_that_come_while_one_is_spoken_wait_their_turn() {
        let now = Instant::from_secs(1000);
        let port = SpeechPort::new();
        port.chain_start(7);
        for text in ["one", "two", "three"] {
            port.chain_offer(text.into(), now);
        }
        // never two at once: one in the queue, the others in the chain
        let one = next(&port).unwrap();
        assert!(next(&port).is_none());
        port.chain_done(&one, now);
        let two = next(&port).unwrap();
        assert!(next(&port).is_none());
        assert_eq!(port.chain_ends(), None);
        port.chain_done(&two, now);
        let three = next(&port).unwrap();
        assert_eq!(
            [one.text.as_str(), two.text.as_str(), three.text.as_str()],
            ["one", "two", "three"]
        );
        // a `say` that is not part of it changes nothing
        let say = port.push(Kind::Say, "hello".into()).unwrap();
        port.chain_done(&say, now);
        assert!(port.chain_current(&three));
        // too many waiting: the oldest goes
        for i in 0..=CHAIN_WAITING {
            port.chain_offer(format!("w{i}"), now);
        }
        assert_eq!(port.chain.borrow().as_ref().unwrap().waiting.len(), CHAIN_WAITING);
        assert_eq!(port.chain.borrow().as_ref().unwrap().waiting[0], "w1");
    }

    #[test]
    fn a_press_ends_the_chain_and_a_new_message_starts_one() {
        let now = Instant::from_secs(1000);
        let port = SpeechPort::new();
        port.chain_start(7);
        port.chain_offer("one".into(), now);
        port.chain_offer("two".into(), now);
        let one = next(&port).unwrap();
        // a press while "one" is spoken: it stops, "two" is not spoken, nor what comes later
        assert_eq!(port.chain_end(), Some(7));
        assert!(one.cancelled.get());
        port.chain_done(&one, now);
        assert!(next(&port).is_none());
        assert!(!port.chain_wants(7, now));
        assert_eq!(port.chain_end(), None);

        // a new message while a reply of the one before is spoken: that one stops, the new
        // chain waits for its own replies
        port.chain_start(7);
        port.chain_offer("old".into(), now);
        let old = next(&port).unwrap();
        assert_eq!(port.chain_start(7), Some(7));
        assert!(old.cancelled.get());
        port.chain_done(&old, now);
        assert_eq!(port.chain_ends(), None, "the new chain is not timed by the old reply");
        assert!(port.chain_wants(7, now + Duration::from_secs(600)));
        port.chain_offer("new".into(), now);
        assert_eq!(next(&port).unwrap().text, "new");
    }

    #[test]
    fn a_say_that_takes_the_place_of_a_reply_moves_the_chain_on() {
        let now = Instant::from_secs(1000);
        let port = SpeechPort::new();
        let _first = port.push(Kind::Say, "a".into()).unwrap();
        port.chain_start(7);
        port.chain_offer("reply".into(), now);
        port.chain_offer("later".into(), now);
        // the queue is full: the next `say` drops the reply, the chain tries the next one,
        // which finds no room either; the chain then waits for more
        let _second = port.push(Kind::Say, "b".into()).unwrap();
        let c = port.chain.borrow();
        let c = c.as_ref().unwrap();
        assert!(c.current.is_none() && c.waiting.is_empty() && c.ends.is_some());
    }

    #[test]
    fn what_say_prints() {
        assert_eq!(Stop::InCall.to_string(), "the station is in a call");
        assert_eq!(Stop::Busy.to_string(), "the speaker is busy");
        assert_eq!(
            Stop::Interrupted("a call").to_string(),
            "stopped: a call began"
        );
        assert_eq!(
            Stop::from(TtsError::NotAvailable).to_string(),
            "speech synthesis is not available for this account"
        );
        assert_eq!(Stop::from(TtsError::Rpc(RpcError::Connect)), Stop::Offline);
        assert_eq!(
            Stop::from(TtsError::Rpc(RpcError::Closed)).to_string(),
            "the speech service failed (rpc: connection closed)"
        );
    }
}
