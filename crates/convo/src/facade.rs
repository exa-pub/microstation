//! The facade: the public API of [`Conversations`]. It takes the UI's actions, runs the
//! controllers and hands view-model updates and service events to the station (through
//! `ctx`, which the controllers share).

use alloc::collections::VecDeque;
use alloc::string::String;
use core::cell::{Cell, RefCell};
use core::convert::Infallible;

use embassy_futures::join::join5;
use embassy_sync::channel::Channel;
use grokclient::http::Connector;
use grokclient::session::{Session, TokenStore};
use uimodel::Action;

use crate::cmds::{ChatCmd, ListCmd, VoiceCmd};
use crate::config::Config;
use crate::ctx::{Conversations, MemPool};
use crate::platform::Platform;
use crate::roster::Roster;
use crate::sync::Notify;

impl<'s, 'a, C: Connector, T: TokenStore, P: Platform> Conversations<'s, 'a, C, T, P> {
    /// `session`: the signed-in (or soon to be signed-in) client. `platform`: audio devices,
    /// blob cache, clock and the way out.
    pub fn new(session: &'s Session<'a, C, T>, platform: &'s P, cfg: Config) -> Self {
        Self {
            session,
            p: platform,
            cfg,
            roster: RefCell::new(Roster::default()),
            roster_changed: Notify::new(),
            list_cmds: Channel::new(),
            chat_cmds: Channel::new(),
            voice_cmds: Channel::new(),
            superseding: Cell::new(0),
            superseded: Notify::new(),
            state_changed: Notify::new(),
            online: Cell::new(true),
            in_call: Cell::new(false),
            idle: Cell::new(false),
            reachable: Cell::new(None),
            needs_login: Cell::new(false),
            outq: RefCell::new(VecDeque::new()),
            out_changed: Notify::new(),
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Offers an action of the UI. `None`: taken. `Some(action)`: not a conversation action,
    /// the station handles it.
    ///
    /// Taken: `LoadBots`, `OpenBot`, `OpenChat`, `OpenMainChat`, `LoadSessions`, `CloseChat`,
    /// `ChatLoadOlder`, `ChatLoadNewer`, `SendText`, `DictateStart`, `DictateStop`,
    /// `DictateCancel`, `CallStart`, `CallInterrupt`, `CallMute`, `CallHangUp`.
    pub fn action(&self, action: Action) -> Option<Action> {
        match action {
            Action::LoadBots => self.list(ListCmd::Load),
            Action::LoadSessions { bot } => self.list(ListCmd::Sessions { bot, user: true }),
            Action::OpenBot { bot } => self.chat(ChatCmd::Open {
                bot,
                session: 0,
                threads: true,
            }),
            Action::OpenChat { bot, session } => self.chat(ChatCmd::Open {
                bot,
                session,
                threads: false,
            }),
            Action::OpenMainChat => self.chat(ChatCmd::OpenMain),
            Action::CloseChat => {
                self.chat(ChatCmd::Close);
                // The dictation sheet goes with the chat.
                self.voice(VoiceCmd::ChatClosed);
            }
            Action::ChatLoadOlder { before } => self.chat(ChatCmd::Older(before)),
            Action::ChatLoadNewer { after } => self.chat(ChatCmd::Newer(after)),
            Action::SendText(text) => self.chat(ChatCmd::Send(text)),
            Action::DictateStart => self.voice(VoiceCmd::DictateStart),
            Action::DictateStop => self.voice(VoiceCmd::DictateStop),
            Action::DictateCancel => self.voice(VoiceCmd::DictateCancel),
            Action::CallStart { bot, session } => self.voice(VoiceCmd::CallStart { bot, session }),
            Action::CallInterrupt => self.voice(VoiceCmd::CallInterrupt),
            Action::CallMute(on) => self.voice(VoiceCmd::CallMute(on)),
            Action::CallHangUp => self.voice(VoiceCmd::CallHangUp),
            other => return Some(other),
        }
        None
    }

    /// The network came up or went away. While offline nothing is dialled; a running call
    /// ends ("connection lost"); lists answer from what is known. Coming back online refreshes
    /// the bots and resumes the open chat from where it was.
    pub fn set_online(&self, online: bool) {
        if self.online.replace(online) != online {
            self.state_changed.notify();
            if online {
                self.list(ListCmd::Refresh);
            } else {
                self.set_reachable(false);
            }
        }
    }

    /// A message the user spoke to a bot (the station heard "Hey Grok, ..." and has the text):
    /// opens the bot's main chat as `Action::OpenChat { bot, session: 0 }` does — the UI gets
    /// the same updates, the station shows the chat screen — and sends `text` as
    /// `Action::SendText` does. One queued operation: the message is sent when the chat is
    /// open, however long that takes; if the chat cannot be opened it is dropped with a
    /// "Message not sent" toast.
    ///
    /// The replies are to be spoken: each finished message the bot writes in the chat after
    /// this one comes as a [`ServiceEvent::SpokenReply`], once and in order (a bot often
    /// answers in several messages: "let me look", then the answer). That goes on until
    /// [`Self::end_spoken`], until nothing has come for `Config::spoken_reply_wait`, until
    /// the bot's turn fails, the chat is closed (or another one opened), or another message
    /// is sent from the chat. Meanwhile an idle bot shows as at work
    /// (`ChatUpdate::Activity(BotActivity::Thinking)`): more may come.
    pub fn send_voice(&self, bot: u32, text: String) {
        self.chat(ChatCmd::OpenSend { bot, text });
    }

    /// No more replies to the spoken message are wanted ([`Self::send_voice`]): the station
    /// has finished with them (the user stopped them, or the bot fell silent).
    pub fn end_spoken(&self) {
        self.chat(ChatCmd::EndSpoken);
    }

    /// Ends a call that is being set up or is up, without a trace: no call record, no
    /// farewell to the bot, no "call" row in the chat, no error message. The UI still gets
    /// `Model::Call` with `CallPhase::Ended(CallEnd::Normal)`. Does nothing when no call is
    /// running. (For a call that should not have been started: the station dials when it
    /// hears its wake phrase and learns a moment later that it was something else.)
    pub fn abort_call(&self) {
        self.voice(VoiceCmd::CallAbort);
    }

    /// The station is idle (screen dimmed, nobody looking): background refreshes slow down.
    pub fn set_idle(&self, idle: bool) {
        self.idle.set(idle);
    }

    /// The account changed (sign-in, sign-out): forgets the bots, closes the chat, ends a
    /// call or dictation. After a sign-in the bots are loaded again by themselves.
    pub fn reset(&self) {
        *self.roster.borrow_mut() = Roster::default();
        self.needs_login.set(false);
        self.reachable.set(None);
        self.chat(ChatCmd::Close);
        self.voice(VoiceCmd::CallHangUp);
        self.voice(VoiceCmd::ChatClosed);
        self.list(ListCmd::Refresh);
        self.state_changed.notify();
        self.roster_changed.notify();
    }

    /// Unread messages over all bots, as last reported with [`ServiceEvent::Unread`].
    pub fn unread(&self) -> u16 {
        self.roster.borrow().unread_total()
    }

    /// Runs the controllers; never returns (drop the future to stop). `voice_net` opens the
    /// connections of `grokvoice` (the realtime socket of a call, the dictation stream with
    /// ALPN `h2`); `mem` is the memory of the voice features: a [`Mem`] that lives as long as
    /// the station, or a [`MemPool`] that hands the buffers out when a dictation or a call
    /// starts and gets them back when it has ended.
    pub async fn run<V: grokvoice::Connector, M: MemPool>(
        &self,
        voice_net: V,
        mem: M,
    ) -> Infallible {
        join5(
            self.out_actor(),
            self.lists_actor(),
            self.chat_actor(),
            self.voice_actor(voice_net, mem),
            self.avatar_actor(),
        )
        .await
        .0
    }
}
