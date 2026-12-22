//! The voice features on the network core: the conversations' microphone, speaker and way
//! out (`chat`), what the station says (`speech`), and "Hey Grok", push-to-talk and the
//! shell's `call` (`wake`).

pub(crate) mod chat;
pub(crate) mod speech;
mod wake;

use alloc::rc::Rc;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use uimodel::{Action, Model, TalkModel};

use crate::hub::{ChatPort, Hub};
use crate::platform::Platform;
use callaudio::preroll::PreRoll;

pub(crate) use wake::{CallCommand, CallRequest, Wake};

/// Transmit buffer of a call (and of a dictation). A call's `session.update` is one WebSocket
/// message built in it: the bot's instructions (21–22 kB observed, they carry context and
/// vary; JSON escaping adds a few percent) + its tools (5.6 kB) + the audio settings — about
/// 28–31 kB for one production bot. With less room the dial fails ("The call could not be set
/// up").
pub const CALL_TX_BYTES: usize = 48 * 1024;

/// What the push-to-talk key does (`Action::TalkStart`, `TalkEnd`, `TalkCancel`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TalkKey {
    /// Record; an exchange that still records or is recognised is dropped.
    Start,
    /// Send what was recorded.
    End,
    /// Drop it.
    Cancel,
}

/// A push-to-talk exchange on the backend's side (`wake`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum TalkState {
    /// None.
    #[default]
    Idle,
    /// Recording or recognising.
    Busy,
    /// The message went to the bot; its replies are to be spoken.
    Waiting { bot: u32, heard: String },
    /// The replies are being spoken (`reply`: the last one so far); more may come.
    Answering { heard: String, reply: String },
}

/// The state of "Hey Grok", push-to-talk and the shell's `call`, which the conversations'
/// microphone and way out, the speech worker, the shell and the action router share.
pub(crate) struct Voice<P: Platform> {
    pub hub: Rc<Hub<P>>,
    /// Which bot "Hey Grok" calls: handle and name (from the conversations' list).
    pub wake_target: RefCell<Option<(u32, String)>>,
    /// The bots the conversations show: handle and name, the main bot first.
    pub bots: RefCell<Vec<(u32, String)>>,
    /// The user's answer to a "Calling …" countdown: go (true) or cancel.
    pub wake_reply: Signal<NoopRawMutex, bool>,
    /// How often the speech service may be asked about the phrase.
    pub wake_limiter: RefCell<crate::wake::ConfirmLimiter>,
    /// What was said behind the wake phrase, for the call that is being set up: its first
    /// microphone stream reads this instead of opening the microphone (see `chat`).
    pub wake_speech: RefCell<Option<Arc<PreRoll>>>,
    /// Did the speech service hear the phrase? `None`: not known yet — nothing of
    /// `wake_speech` leaves the station before it is `Some(true)`.
    pub wake_confirmed: Cell<Option<bool>>,
    /// ... and "look at `wake_confirmed` again".
    pub wake_news: Signal<NoopRawMutex, ()>,
    /// The call's microphone is live: what was buffered has been handed over.
    pub wake_live: Signal<NoopRawMutex, ()>,
    /// Milliseconds of buffered speech the call was handed.
    pub wake_buffered_ms: Cell<u32>,
    /// A call (or its set-up) has ended.
    pub call_over: Signal<NoopRawMutex, ()>,
    /// The shell's `call` command ...
    pub call_requests: Channel<NoopRawMutex, CallRequest, 2>,
    /// ... and the answer for it (exit status, text).
    pub call_reply: Signal<NoopRawMutex, (i32, String)>,
    /// Push-to-talk (`wake`): what the held key does, in order (a slow panel hands over a
    /// press and its release at once). A `Start` empties it: at most one `End` and one
    /// `Cancel` follow.
    pub talk_keys: Channel<NoopRawMutex, TalkKey, 4>,
    /// ... and where the exchange is.
    pub talk: RefCell<TalkState>,
}

impl<P: Platform> Voice<P> {
    // (built in a frame of its own, not in the composition root's: that one is under the
    // whole cloud side)
    #[inline(never)]
    pub fn new(hub: Rc<Hub<P>>) -> Rc<Self> {
        Rc::new(Self {
            hub,
            wake_target: RefCell::new(None),
            bots: RefCell::new(Vec::new()),
            wake_reply: Signal::new(),
            wake_limiter: RefCell::new(Default::default()),
            wake_speech: RefCell::new(None),
            wake_confirmed: Cell::new(None),
            wake_news: Signal::new(),
            wake_live: Signal::new(),
            wake_buffered_ms: Cell::new(0),
            call_over: Signal::new(),
            call_requests: Channel::new(),
            call_reply: Signal::new(),
            talk_keys: Channel::new(),
            talk: RefCell::new(TalkState::Idle),
        })
    }

    /// The user's actions that belong here; `Some`: not one of them (a call to a bot comes
    /// back as `CallStart` for the conversations).
    pub fn action(&self, chat: &dyn ChatPort, action: Action) -> Option<Action> {
        match action {
            // the user's answer to "Calling …" / "Listening …"
            Action::WakeCallGo => self.wake_reply.signal(true),
            Action::WakeCallCancel => self.wake_reply.signal(false),
            // push-to-talk: the message path of "Hey Grok" without the phrase
            Action::TalkStart | Action::TalkEnd | Action::TalkCancel => {
                self.talk_action(chat, &action)
            }
            // a call to a bot's main chat (`None`: the bot "Hey Grok" calls)
            Action::CallBot { bot } => {
                let main = || self.wake_target.borrow().as_ref().map(|(b, _)| *b);
                match bot.or_else(main) {
                    Some(bot) => return Some(Action::CallStart { bot, session: 0 }),
                    None => log::info!("cloud: no bot to call"),
                }
            }
            other => return Some(other),
        }
        None
    }

    /// A reply to a push-to-talk exchange is being spoken: the frontend shows it.
    pub fn talk_speaking(&self, text: &str) {
        let mut talk = self.talk.borrow_mut();
        if let TalkState::Waiting { heard, .. } | TalkState::Answering { heard, .. } = &*talk {
            let heard = heard.clone();
            *talk = TalkState::Answering {
                heard: heard.clone(),
                reply: text.into(),
            };
            drop(talk);
            self.hub.tell_ui(Model::Talk(Some(TalkModel::Answering {
                heard,
                reply: text.into(),
            })));
        }
    }

    /// The replies to a push-to-talk exchange have ended: the last one stays on the screen.
    pub fn talk_over(&self) {
        let state = core::mem::take(&mut *self.talk.borrow_mut());
        match state {
            TalkState::Answering { heard, reply } => {
                self.hub
                    .tell_ui(Model::Talk(Some(TalkModel::Answered { heard, reply })));
            }
            // (closed before a reply came: the frontend has nothing to show)
            TalkState::Waiting { .. } => {}
            other => *self.talk.borrow_mut() = other,
        }
    }
}

/// The memory of a call or a dictation, allocated when one starts and freed when it has
/// ended: a call's playout buffer (48 kB per second of bot speech) and a dictation's recording
/// (32 kB per second; it is sent whole when the user has finished) are never needed together,
/// and neither while the station does something else.
#[derive(Default)]
pub(crate) struct VoiceMem {
    playout_samples: usize,
    dictation_bytes: usize,
    rx: Vec<u8>,
    tx: Vec<u8>,
    hold: Vec<u8>,
    audio: Vec<u8>,
    playout: Vec<i16>,
}

impl VoiceMem {
    /// Room for `playout_samples` of a call's answer, `dictation_bytes` of a dictation.
    pub(crate) fn new(playout_samples: usize, dictation_bytes: usize) -> Self {
        Self {
            playout_samples,
            dictation_bytes,
            ..Self::default()
        }
    }
}

impl convo::MemPool for VoiceMem {
    fn take(&mut self, what: convo::MemUse) -> convo::Mem<'_> {
        self.rx = alloc::vec![0u8; 2048];
        match what {
            convo::MemUse::Call => {
                self.tx = alloc::vec![0u8; CALL_TX_BYTES];
                // (16 kB: tool arguments whole; PSRAM, as every block of 256 bytes or more —
                // plain bytes the APP core's reader writes alone while the call is offloaded)
                self.hold = alloc::vec![0u8; grokvoice::call::CALL_HOLD];
                // (not zeroed: the playout writes it as the audio arrives, `convo::Mem`)
                self.playout = Vec::with_capacity(self.playout_samples);
            }
            convo::MemUse::Dictation => {
                self.tx = alloc::vec![0u8; 4096];
                // (not zeroed: the recording writes it as it arrives, `convo::Mem`)
                self.audio = Vec::with_capacity(self.dictation_bytes);
            }
        }
        convo::Mem {
            rx: &mut self.rx,
            tx: &mut self.tx,
            hold: &mut self.hold,
            audio: &mut self.audio,
            playout: &mut self.playout,
        }
    }

    fn give_back(&mut self) {
        (self.rx, self.tx, self.hold, self.audio) = Default::default();
        self.playout = Vec::new();
    }
}
