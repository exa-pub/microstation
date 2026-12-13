//! The commands the facade queues for the controllers (and the controllers for each other).
use alloc::string::String;

pub(crate) enum ListCmd {
    /// The user asked for the bots list.
    Load,
    /// Read the bots again in the background.
    Refresh,
    /// The sessions of a bot (`user`: asked for on the threads screen).
    Sessions {
        bot: u32,
        user: bool,
    },
    MarkRead(u32),
}

pub(crate) enum ChatCmd {
    /// Open a chat of a bot (`session` 0: the main one). `threads`: also look for the bot's
    /// other sessions.
    Open {
        bot: u32,
        session: u32,
        threads: bool,
    },
    /// Open the main chat of the main bot.
    OpenMain,
    Close,
    Older(u32),
    Newer(u32),
    Send(String),
    /// Open the main chat of a bot and send a message whose reply is to be spoken
    /// (`Conversations::send_voice`).
    OpenSend {
        bot: u32,
        text: String,
    },
    /// The replies to the spoken message are no longer spoken
    /// (`Conversations::end_spoken`).
    EndSpoken,
    /// A voice call from this chat is over. `recorded`: the call record was stored, so the
    /// service writes the call's row.
    CallEnded {
        duration_ms: u64,
        recorded: bool,
    },
}

impl ChatCmd {
    /// Makes whatever the chat actor is doing for the current chat pointless.
    pub(crate) fn supersedes(&self) -> bool {
        matches!(
            self,
            ChatCmd::Open { .. } | ChatCmd::OpenMain | ChatCmd::OpenSend { .. } | ChatCmd::Close
        )
    }
}

pub(crate) enum VoiceCmd {
    DictateStart,
    DictateStop,
    DictateCancel,
    CallStart {
        bot: u32,
        session: u32,
    },
    CallInterrupt,
    CallMute(bool),
    CallHangUp,
    /// End the call (or its set-up) without a trace: no record, no farewell, no chat row.
    CallAbort,
    /// The chat screen was left: the dictation sheet is gone.
    ChatClosed,
}
