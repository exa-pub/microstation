//! What a call is dialled with: the secret, the settings, the caller's buffers.

use super::*;

/// The credential that accompanies the client secret of a server-run call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndUserCredential<'a> {
    None,
    PartnerToken(&'a str),
    CursorGrant(&'a str),
}

/// The answer of `GrokBotService/MintSandVoiceCallSecret` (the embedder mints through
/// `grokclient`; a secret is good for one dial).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceSecret<'a> {
    /// `wss://api.x.ai/v1/realtime[/bots/<id>]`.
    pub websocket_url: &'a str,
    pub model: &'a str,
    pub client_secret: &'a str,
    pub credential: EndUserCredential<'a>,
    pub expires_at_unix_seconds: i64,
    /// `true`: the server runs prompt and tools; the client only moves audio.
    pub server_run: bool,
}

impl<'a> VoiceSecret<'a> {
    pub fn from_mint(resp: &'a grokpb::aiserver::v1::MintSandVoiceCallSecretResponse) -> Self {
        use grokpb::aiserver::v1::mint_sand_voice_call_secret_response::EndUserCredential as E;
        Self {
            websocket_url: &resp.websocket_url,
            model: &resp.model,
            client_secret: &resp.client_secret,
            credential: match &resp.end_user_credential {
                Some(E::XaiPartnerToken(t)) => EndUserCredential::PartnerToken(t),
                Some(E::CursorGrant(g)) => EndUserCredential::CursorGrant(g),
                None => EndUserCredential::None,
            },
            expires_at_unix_seconds: resp.expires_at_unix_seconds,
            server_run: resp.server_run,
        }
    }

    /// `true` if the clock is set and the secret's lifetime is over.
    pub fn is_expired(&self, clock: &impl Clock) -> bool {
        let now = clock.unix_millis();
        now != 0
            && self.expires_at_unix_seconds > 0
            && now / 1000 >= self.expires_at_unix_seconds as u64
    }

    /// The desktop only dials `wss://api.x.ai/…`; production builds should check this.
    pub fn is_production_host(&self) -> bool {
        self.websocket_url.starts_with("wss://api.x.ai/")
    }
}

/// Settings of a call.
#[derive(Debug, Clone)]
pub struct CallConfig<'a> {
    /// Duplex class of the board (`BoardCaps`): half-duplex, full-duplex without echo
    /// cancellation, or full-duplex with AEC / headset.
    pub duplex: Duplex,
    /// Sample rate of the frames given to `push_mic`: 16000 or 24000.
    pub mic_rate: u32,
    /// Sample rate of the caller's audio on the wire (`session.update`'s input format):
    /// [`uplink_rate`] of `mic_rate` unless set otherwise; 16000 or 24000.
    pub wire_mic_rate: u32,
    /// Sample rate delivered to the sink: 24000 or 16000.
    pub speaker_rate: u32,
    /// `agent.voice_id`, if the bot has one.
    pub voice: Option<&'a str>,
    /// Transcription language hint (two-letter code); `None` for automatic.
    pub language_hint: Option<&'a str>,
    /// `agent.voice_speed`.
    pub speed: Option<f32>,
    /// App-run calls only: prompt from `VoiceCallHarnessSession`.
    pub instructions: Option<&'a str>,
    /// App-run calls only: the `tools` array as JSON text.
    pub tools_json: Option<&'a str>,
    /// Audio per `input_audio_buffer.append` frame, in milliseconds (bounded by the transmit
    /// buffer).
    pub mic_chunk_ms: u16,
    /// Extra headers for the WebSocket upgrade (the desktop is a browser and sends `Origin`).
    pub extra_headers: &'a [(&'a str, &'a str)],
    /// Budget for connecting and upgrading.
    pub dial_timeout: Duration,
    /// After the first `ping` event, this long without any frame means the path is dead.
    pub silence_timeout: Duration,
    /// Turn manager tuning; `None`: `TurnConfig::new(duplex, mic_rate)`.
    pub turn: Option<TurnConfig>,
    /// `Duplex::Full` only: also detect the user talking over the bot locally (a VAD on the
    /// clean microphone signal) and stop playback at once, instead of waiting for the server's
    /// `speech_started`. That event travels in the same stream as the audio and can sit
    /// behind seconds of it while the playout buffer is full.
    pub local_barge_in: bool,
}

impl CallConfig<'_> {
    pub fn new(duplex: Duplex, mic_rate: u32, speaker_rate: u32) -> Self {
        Self {
            duplex,
            mic_rate,
            wire_mic_rate: uplink_rate(mic_rate),
            speaker_rate,
            voice: None,
            language_hint: None,
            speed: None,
            instructions: None,
            tools_json: None,
            mic_chunk_ms: 40,
            extra_headers: &[],
            dial_timeout: Duration::from_secs(15),
            silence_timeout: Duration::from_secs(20),
            turn: None,
            local_barge_in: true,
        }
    }
}

/// Hold buffer of a call whose tools the client runs: the longest tool arguments it takes
/// whole (longer ones come with `truncated`). A `send_task` request may have 2000 characters
/// (`harness::TASK_REQUEST_MAX`); written as `\uXXXX` each — a server may escape what is not
/// ASCII; Cyrillic as plain UTF-8 is 2 bytes — that is 12 000 bytes, and 4 kB remain for the
/// rest of the arguments. The session keeps a second buffer of this size for the event's text.
pub const CALL_HOLD: usize = 16 * 1024;

/// Caller-supplied memory of a call. Sizes: `rx` ≥ 512 (2 kB recommended: it is the unit in
/// which socket data is read), `tx` ≥ 1024 (4 kB recommended: 40 ms audio frames need 2.7 kB;
/// an app-run `session.update` with a long prompt must fit), `hold` ≥ 256 (1 kB recommended:
/// the longest caption, user transcript or tool arguments handed out in one piece;
/// [`CALL_HOLD`] when the client runs the tools).
pub struct CallBuffers<'b> {
    pub rx: &'b mut [u8],
    pub tx: &'b mut [u8],
    pub hold: &'b mut [u8],
}
