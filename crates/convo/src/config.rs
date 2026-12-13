//! Settings of [`crate::Conversations`]. The defaults suit the M5Stack Core2.

use alloc::string::String;

use embassy_time::Duration;
use grokclient::chats::WatchConfig;
use grokvoice::dictation::DictationPath;

/// Picture avatars (`GrokBotAgent.avatar_url`).
#[derive(Debug, Clone)]
pub struct AvatarConfig {
    /// Side of the square bitmap handed to the UI, in pixels (it resamples to the sizes it
    /// draws: 64, 32, 21, 16). 0 turns picture avatars off: only the generated characters
    /// are shown.
    pub px: u16,
    /// Largest download accepted.
    pub max_bytes: u32,
    /// Largest width or height of a PNG (decoded row by row: costs two rows of memory).
    pub max_dim: u32,
    /// Largest width or height of a JPEG (decoded in one piece: `3 * w * h` bytes while it
    /// is being scaled).
    pub jpeg_max_dim: u32,
    /// At most this many bots get a picture (each costs `2 * px * px` bytes in the UI).
    pub max_pictures: usize,
    /// What shows through transparent pixels, `0xRRGGBB`.
    pub matte: u32,
    /// Budget for one download.
    pub timeout: Duration,
    /// A failed download is tried again after this long.
    pub retry: Duration,
}

impl Default for AvatarConfig {
    fn default() -> Self {
        Self {
            px: 64,
            max_bytes: 256 * 1024,
            max_dim: 2048,
            jpeg_max_dim: 640,
            max_pictures: 24,
            matte: 0x1f_1f1f,
            timeout: Duration::from_secs(20),
            retry: Duration::from_secs(600),
        }
    }
}

/// Dictation (speech → text → message).
#[derive(Debug, Clone)]
pub struct DictationConfig {
    /// Which RPC recognises the speech; `Unary`, the only transport: `TranscribeAudio` with a
    /// 16 kHz mono WAV body over plain HTTP/1.1 — records into [`crate::Mem::audio`] first,
    /// then uploads; production returned the spoken sentence word for word (live,
    /// 2026-12-09).
    pub path: DictationPath,
    /// Two-letter language code; `None`: let the server detect it (as the desktop does).
    pub language: Option<String>,
    /// Stop by itself when the speaker has finished (local VAD: 0.8 s of silence after
    /// speech).
    pub auto_stop: bool,
    /// Longest recording. The audio buffer ([`crate::Mem::audio`], 32 kB
    /// per second) ends it earlier if it is smaller: the recording stops, the UI is told
    /// (`Recognising`) and what was recorded is recognised.
    pub max_duration: Duration,
    /// Recordings shorter than this are not sent ("nothing was recognised").
    pub min_duration: Duration,
}

impl Default for DictationConfig {
    fn default() -> Self {
        Self {
            path: DictationPath::Unary,
            language: None,
            auto_stop: true,
            max_duration: Duration::from_secs(60),
            min_duration: Duration::from_millis(300),
        }
    }
}

/// How a voice call is set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallMode {
    /// What the desktop app does: prompt and tools from `VoiceCallHarnessSession`, an empty
    /// mint request, tool calls relayed to `VoiceCallHarnessTool`, the call record and the
    /// farewell afterwards.
    AppRun,
    /// Ask for a server-run call first (the server runs prompt and tools, the device only
    /// moves audio); fall back to app-run when the server does not grant it. Unverified
    /// against production.
    PreferServerRun,
}

/// Voice calls.
#[derive(Debug, Clone)]
pub struct CallConfig {
    pub mode: CallMode,
    /// Transcription language hint (two-letter code); `None`: the bot's `voice_language`
    /// unless that is `auto`.
    pub language_hint: Option<String>,
    /// Audio per `input_audio_buffer.append` frame.
    pub mic_chunk_ms: u16,
    /// Budget for each backend RPC of the call set-up and for a tool call.
    pub rpc_timeout: Duration,
    /// Store the call record and say good-bye through the harness after an app-run call
    /// (what makes the call show up in the chat).
    pub record: bool,
    /// Bot audio collected before an answer starts playing (and before it resumes after a
    /// gap). It must exceed what the speaker path swallows at once (its queue and driver
    /// buffer): the playout hands audio over as fast as the speaker takes it, and an answer
    /// that starts with less than that in reserve runs dry once right after its start.
    pub prebuffer_ms: u16,
    /// App-run calls: if the caller says nothing after the line is up, ask the bot to greet,
    /// as the desktop app does. The wait is the harness session's `user_first_grace_ms`
    /// (5 s if it names none); the server hearing sound holds it (`speech_started` pauses,
    /// `speech_stopped` starts the whole wait again), and so does a microphone that could not
    /// be opened yet or that still holds buffered speech
    /// ([`crate::MicStream::speech_pending`]); a recognised caller turn or anything the bot
    /// says ends it for the rest of the call. `false`: a call in which nobody speaks stays
    /// silent.
    pub greeting: bool,
    /// Where the realtime socket is expected before the mint names it (`wss://api.x.ai`, the
    /// only origin the desktop dials). The call opens its connection there while the
    /// backend's part of the set-up runs (on the station that hides the TLS handshake, ~0.8 s
    /// of the chip, behind the ~0.8 s the backend takes) and uses it if the mint names the
    /// same host and port; otherwise it is closed unused. `None` (the default): the
    /// connection is opened after the mint.
    pub realtime_origin: Option<String>,
    /// While work handed on in an app-run call (`send_task`) is outstanding, the newest rows
    /// of the bot's chat are read this often for its answer to the call (one small unary
    /// call on the connection the call's tools use).
    pub news_poll: Duration,
}

impl Default for CallConfig {
    fn default() -> Self {
        Self {
            mode: CallMode::AppRun,
            language_hint: None,
            mic_chunk_ms: 40,
            rpc_timeout: Duration::from_secs(20),
            record: true,
            prebuffer_ms: 80,
            greeting: true,
            realtime_origin: None,
            news_poll: Duration::from_secs(3),
        }
    }
}

/// Settings of [`crate::Conversations`].
#[derive(Debug, Clone)]
pub struct Config {
    /// Bots shown (at most `uimodel::MAX_LIST_ITEMS`): the main bot, then the most recently
    /// active ones.
    pub max_bots: usize,
    /// Bots looked at when the account has more than `max_bots` (bounds the transient memory
    /// of a list refresh: about 0.4 kB per bot).
    pub scan_bots: usize,
    /// Bytes kept of a last-message preview.
    pub preview_bytes: usize,
    /// Show only bots that run server-side (`harness == "temporal"`), as the desktop's
    /// roster does: the transcript RPCs are known to serve those.
    pub server_run_only: bool,
    /// The bots list (`ListGrokBotAgents`) is read again this often while online.
    pub bots_refresh: Duration,
    /// As `bots_refresh` while the station is idle ([`crate::Conversations::set_idle`]).
    pub idle_refresh: Duration,
    /// Keep a transcript watch open while no chat is on screen: unread marks, previews and
    /// "typing" then arrive as they happen (this is where the desktop gets them from). It
    /// costs one long-lived connection. Off: that state is only fresh while a chat is open,
    /// or through `status_poll`.
    pub live_roster: bool,
    /// Ask `ListGrokBotAgentStatuses` (the desktop never calls it; production serves it in
    /// 0.2–0.35 s) for unread marks, previews and activity: once right after the first bots
    /// list — so that they do not wait for the snapshot of a transcript watch that can take
    /// many seconds to open — and then this often. `None`: that state comes from the watch
    /// alone.
    pub status_poll: Option<Duration>,
    /// Ask for a bot's other sessions (`ListGrokBotAgentSessions`) when its chat is opened;
    /// the threads button only appears when there is more than one. The desktop has no such
    /// list for ordinary bots; a server without the RPC is asked once.
    pub sessions: bool,
    /// Rows fetched per page (opening a chat, paging; at most `uimodel::MAX_CHAT_ROWS`).
    pub page_rows: u32,
    /// Bytes kept of one transcript row; longer text is cut and ends with "…". The default,
    /// `uimodel::MAX_ROW_BYTES`, keeps whole replies (the texts go to the UI in PSRAM).
    pub row_bytes: usize,
    /// Pass `tool-call` rows on to the UI. It keeps them but draws them only after
    /// `uimodel::Model::ShowToolRows(true)` (the desktop never shows them).
    pub tool_rows: bool,
    /// A time separator ("Today 4:11 AM") goes between two rows that are further apart than
    /// this, or on different days. `None`: no separators.
    pub separator_gap: Option<Duration>,
    /// Show the reply while it is being written when the server sends previews (the desktop
    /// shows only "Typing…").
    pub previews: bool,
    /// Mark a chat as read when it is opened and when replies arrive while it is open.
    pub mark_read: bool,
    /// Transcript watch settings (stall watchdog, redial backoff, buffers).
    pub watch: WatchConfig,
    /// How long the echo of a sent message may take before the chat is re-read.
    pub echo_timeout: Duration,
    /// After a send, while the open chat's transcript watch is not connected (production
    /// takes 3 to 16 s to answer a watch at all, and every redial costs the same), the chat's
    /// newest rows (`ListGrokBotTranscriptEntries`, 5 rows) and the bot's live state
    /// (`ListGrokBotAgentStatuses`) are polled this often: the echo, the status line and the
    /// reply then do not wait for the watch. The first poll comes after at most one second.
    pub send_poll: Duration,
    /// Polling after a send ends when the watch is connected, when the bot is idle again
    /// after its reply arrived, or after this long.
    pub send_poll_max: Duration,
    /// Bytes of a reply handed out to be spoken
    /// ([`crate::ServiceEvent::SpokenReply`]): a longer one is cut at the end of a sentence,
    /// or else of a word.
    pub spoken_reply_bytes: usize,
    /// How long the replies to a spoken message ([`crate::Conversations::send_voice`]) are
    /// waited for, the first one and each next one; after that nothing more is spoken.
    pub spoken_reply_wait: Duration,
    /// Retries of a send after a network error (with the same message id).
    pub send_retries: u8,
    pub avatars: AvatarConfig,
    pub dictation: DictationConfig,
    pub call: CallConfig,
    /// Period of audio level reports while dictating or in a call.
    pub level_period: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_bots: uimodel::MAX_LIST_ITEMS,
            scan_bots: 256,
            preview_bytes: 120,
            server_run_only: true,
            bots_refresh: Duration::from_secs(60),
            idle_refresh: Duration::from_secs(300),
            live_roster: true,
            status_poll: None,
            sessions: true,
            page_rows: 12,
            row_bytes: uimodel::MAX_ROW_BYTES,
            tool_rows: true,
            separator_gap: Some(Duration::from_secs(15 * 60)),
            previews: true,
            mark_read: true,
            watch: WatchConfig::default(),
            echo_timeout: Duration::from_secs(10),
            send_poll: Duration::from_millis(2500),
            send_poll_max: Duration::from_secs(180),
            spoken_reply_bytes: 600,
            spoken_reply_wait: Duration::from_secs(120),
            send_retries: 2,
            avatars: AvatarConfig::default(),
            dictation: DictationConfig::default(),
            call: CallConfig::default(),
            level_period: Duration::from_millis(50),
        }
    }
}

impl Config {
    pub(crate) fn page(&self) -> u32 {
        self.page_rows.clamp(1, uimodel::MAX_CHAT_ROWS as u32)
    }

    pub(crate) fn shown_bots(&self) -> usize {
        self.max_bots.clamp(1, uimodel::MAX_LIST_ITEMS)
    }
}
