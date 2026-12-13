//! Runtime configuration of the emulator. Everything here can be changed while the server
//! runs (`PATCH /control/config`, [`crate::Fake::update_config`]).

use serde::{Deserialize, Serialize};

/// How strictly `x-cursor-checksum` is checked on user RPCs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksumMode {
    /// Not looked at, except by `RegisterSandMachine`, which needs the machine id in it.
    Off,
    /// Must be well formed and name a machine id; a wrong time bucket is only recorded as a
    /// violation.
    Lenient,
    /// As lenient, and the time bucket must be within one bucket (about 17 minutes) of the
    /// server clock, else the call is refused.
    Strict,
}

/// When responses are gzip-compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Compression {
    Never,
    /// Only if the client advertised gzip (`Accept-Encoding` / `Connect-Accept-Encoding`).
    Advertised,
    /// Regardless of what the client advertised: the "production compresses anyway" test.
    Always,
}

/// Which `Sec-WebSocket-Protocol` the realtime endpoint selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EchoSubprotocol {
    /// The first one the client offered (`xai-client-secret.<secret>`).
    First,
    /// None: the response has no `Sec-WebSocket-Protocol` header.
    None,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    // --- account ------------------------------------------------------------------------------
    /// `authId` / JWT `sub` / `GetMe.auth_id` of the one account every login gets.
    pub auth_id: String,
    pub email: String,
    /// `selectedTeamId` returned by a login, if any.
    pub team_id: Option<i64>,

    // --- auth ---------------------------------------------------------------------------------
    /// Complete every login at the first poll, like the Go `fakesand` (no approval needed).
    pub auto_approve: bool,
    /// `false` makes `/auth/login_intent` answer 404, which sends clients to the legacy flow.
    pub login_intent_enabled: bool,
    /// Short code for the next intents instead of a random `ABCD-1234`.
    pub fixed_short_code: Option<String>,
    /// Lifetime of access tokens (production: 25 h).
    pub access_ttl_secs: f64,
    /// Whether `/oauth/token` returns a new refresh token and invalidates the old one.
    pub refresh_rotates: bool,
    /// Whether `/oauth/token` includes `expires_in`.
    pub refresh_sends_expires_in: bool,
    /// Accepted distance between a DPoP proof's `iat` and the server clock.
    pub dpop_iat_tolerance_secs: i64,
    /// Added to the host clock to get the server clock (`Date` header, `iat` checks, token
    /// `exp`). Set it to test a device without correct time.
    pub clock_offset_secs: i64,

    // --- headers ------------------------------------------------------------------------------
    /// `true`: a request that breaks its header profile is refused (`invalid_argument`).
    /// `false`: it is served and the problem is recorded under `/control/violations`.
    pub strict_headers: bool,
    pub checksum: ChecksumMode,
    /// Oldest accepted `x-cursor-client-version` (`MAJOR.MINOR.PATCH`); older clients get
    /// `failed_precondition` with `ErrorDetails.error = ERROR_OUTDATED_CLIENT`.
    pub min_client_version: Option<String>,

    // --- computer channel -----------------------------------------------------------------------
    /// 0..=4, see `aiserver.v1.PrivacyMode` (2 = NO_TRAINING).
    pub privacy_mode: i32,
    /// Refuse to issue a credential for a machine that never registered.
    pub require_registration: bool,
    /// `server_authoritative` of issued credentials (true on the reference account).
    pub server_authoritative: bool,
    /// Lifetime of computer credentials (production: 14 days).
    pub credential_ttl_secs: f64,
    /// Period of Watch `heartbeat` events. 0 disables them (the client's 15 s watchdog fires).
    /// Production: 10 s (live-verified 2026-12); the default here is shorter to keep tests quick.
    pub heartbeat_interval_ms: u64,
    /// Server-side lifetime of a Watch stream; it then ends cleanly and the client redials.
    pub watch_lifetime_ms: Option<u64>,
    /// Hold back the `connected` event of new Watch streams until this is cleared.
    pub hold_connected: bool,
    /// An item handed out by Poll and not acknowledged is handed out again once this much time
    /// has passed (0: by the very next poll that does not acknowledge it).
    pub redelivery_delay_ms: u64,
    /// Submit accepts at most this many frames per call (`accepted_count` < frames).
    pub submit_accept_limit: Option<u32>,

    // --- encoding -----------------------------------------------------------------------------
    pub compression: Compression,

    // --- chats --------------------------------------------------------------------------------
    /// Pause between accepting a message and the bot starting to write.
    pub reply_delay_ms: u64,
    /// Pause between reply-preview frames.
    pub reply_chunk_delay_ms: u64,
    /// Send `reply_preview` frames while the reply is being written.
    pub reply_previews: bool,
    /// Add the reply row first with `"streaming": true` and empty content, then update it.
    pub reply_streaming_row: bool,
    /// How long `WatchGrokBotTranscripts` takes to answer at all: production sends neither the
    /// response head nor any frame until its first frame is ready, which took 0.4 s at a quiet
    /// hour and 3 to 16 s at a busy one (live, 2026-12). 0 here keeps tests quick; set a few
    /// seconds to see what a client does with a slow watch.
    pub transcript_watch_delay_ms: u64,
    /// Period of transcript-watch heartbeats.
    pub transcript_heartbeat_ms: u64,
    /// `connected.absolute_lifetime_ms` of the transcript watch; the stream ends after it.
    pub transcript_lifetime_ms: u64,
    /// Row bodies larger than this are listed as `blob_hash` instead of inline.
    pub blob_threshold_bytes: u32,
    /// Hand out `avatar_url`s the way production does (live-verified 2026-12): presigned
    /// object-store URLs of about 1.9 kB whose query (the signature) is different in every
    /// `ListGrokBotAgents` answer while the path stays the same. `false`: as seeded.
    pub avatar_url_signed: bool,

    // --- speech -------------------------------------------------------------------------------
    /// Transcript when nothing is scripted.
    pub stt_default_text: String,
    /// Whether `TranscribeAudio` takes `audio/wav` (unknown for production).
    pub transcribe_accepts_wav: bool,
    /// `mp3` (silent MPEG-2 Layer III frames, `audio/mpeg`) or `wav` (PCM16 24 kHz beeps).
    pub tts_format: String,
    /// Answer `TextToSpeech` with `permission_denied` (plan without speech synthesis).
    pub tts_denied: bool,

    // --- voice --------------------------------------------------------------------------------
    /// Grant server-run calls to clients that accept them.
    pub voice_server_run: bool,
    pub voice_model: String,
    /// Origin of the realtime socket as the mint advertises it (`wss://api.x.ai` for clients
    /// that insist on the production origin, as the desktop does); default: this server's own
    /// address.
    pub voice_ws_base: Option<String>,
    pub voice_secret_ttl_secs: i64,
    pub voice_echo_subprotocol: EchoSubprotocol,
    /// Use the older event names `response.audio.delta` / `response.audio_transcript.*`
    /// instead of `response.output_audio.delta` / `response.output_audio_transcript.*`.
    pub voice_legacy_event_names: bool,
    /// Write the `type` key first in every realtime event (most servers do) instead of in
    /// alphabetical key order. Clients must not depend on either order.
    pub voice_type_first: bool,
    /// Period of `ping` events on the realtime socket (0: none).
    pub voice_ping_interval_ms: u64,
    /// Server VAD: mean absolute amplitude (0..32767) of a 20 ms block that counts as speech.
    pub voice_vad_threshold: u32,
    /// Server VAD: silence that ends a turn.
    pub voice_vad_silence_ms: u32,
    /// Server VAD: speech needed to start a turn.
    pub voice_vad_min_speech_ms: u32,
    /// Length of the synthetic reply when nothing is scripted.
    pub voice_reply_ms: u32,
    /// Audio per `response.output_audio.delta` event.
    pub voice_delta_ms: u32,
    /// Reply audio is sent this many times faster than real time.
    pub voice_pace: f64,
    /// `user_first_grace_ms` of `VoiceCallHarnessSession`: how long a client waits for the
    /// caller to speak before it asks the bot to greet (production: 3000).
    pub voice_first_grace_ms: u32,
    /// Size of the prompt `VoiceCallHarnessSession` hands out (0: one short sentence).
    /// Production's was 21–22 kB (live, 2026-12), which makes the client's `session.update`
    /// one WebSocket message of about 30 kB.
    pub voice_instructions_bytes: u32,
    /// Strict tool continuation, as the desktop expects of the service: a tool's output
    /// (`function_call_output`) is not followed by speech of its own; the client asks with
    /// `response.create`. Off: the model answers the output at once (and a `response.create`
    /// during that answer is refused, as the service refuses a second active response).
    pub voice_strict_tools: bool,

    // --- desktop feature gates ----------------------------------------------------------------
    /// Gates that `AnalyticsService/BootstrapStatsig` reports as on (the desktop shows its
    /// voice-chat button only with `sand_voice_call`).
    pub statsig_gates: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            auth_id: "user_01FAKEGROKACCOUNT0000000000".into(),
            email: "station@example.invalid".into(),
            team_id: None,
            auto_approve: false,
            login_intent_enabled: true,
            fixed_short_code: None,
            access_ttl_secs: 25.0 * 3600.0,
            refresh_rotates: true,
            refresh_sends_expires_in: true,
            dpop_iat_tolerance_secs: 60,
            clock_offset_secs: 0,
            strict_headers: false,
            checksum: ChecksumMode::Lenient,
            min_client_version: None,
            privacy_mode: 2,
            require_registration: true,
            server_authoritative: true,
            credential_ttl_secs: 14.0 * 86400.0,
            heartbeat_interval_ms: 5000,
            watch_lifetime_ms: None,
            hold_connected: false,
            redelivery_delay_ms: 0,
            submit_accept_limit: None,
            compression: Compression::Advertised,
            reply_delay_ms: 150,
            reply_chunk_delay_ms: 60,
            reply_previews: true,
            reply_streaming_row: false,
            transcript_watch_delay_ms: 0,
            transcript_heartbeat_ms: 10_000,
            transcript_lifetime_ms: 15 * 60 * 1000,
            blob_threshold_bytes: 256 * 1024,
            avatar_url_signed: true,
            stt_default_text: "hello from the fake speech recognizer".into(),
            transcribe_accepts_wav: true,
            tts_format: "mp3".into(),
            tts_denied: false,
            voice_server_run: true,
            voice_model: "grok-voice-fake".into(),
            voice_ws_base: None,
            voice_secret_ttl_secs: 60,
            voice_echo_subprotocol: EchoSubprotocol::First,
            voice_legacy_event_names: false,
            voice_type_first: false,
            voice_ping_interval_ms: 5000,
            voice_vad_threshold: 600,
            voice_vad_silence_ms: 300,
            voice_vad_min_speech_ms: 60,
            voice_reply_ms: 1200,
            voice_delta_ms: 100,
            voice_pace: 4.0,
            voice_first_grace_ms: 1500,
            voice_instructions_bytes: 0,
            voice_strict_tools: false,
            statsig_gates: ["sand_voice_call", "sand_grok_main_agent", "sand_transcript_server_tail", "grok_bot_multiplayer"].map(String::from).to_vec(),
        }
    }
}

impl Config {
    /// Applies a JSON object of field overrides. Unknown fields are an error.
    pub fn patched(&self, patch: &serde_json::Value) -> Result<Config, String> {
        let mut value = serde_json::to_value(self).map_err(|e| e.to_string())?;
        let (Some(target), Some(patch)) = (value.as_object_mut(), patch.as_object()) else {
            return Err("config patch must be a JSON object".into());
        };
        for (key, v) in patch {
            if !target.contains_key(key) {
                return Err(format!("unknown config field {key:?}"));
            }
            target.insert(key.clone(), v.clone());
        }
        serde_json::from_value(value).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_merges_and_rejects_unknown() {
        let base = Config::default();
        let next = base.patched(&serde_json::json!({"access_ttl_secs": 5, "checksum": "strict", "team_id": 42})).unwrap();
        assert_eq!(next.access_ttl_secs, 5.0);
        assert_eq!(next.checksum, ChecksumMode::Strict);
        assert_eq!(next.team_id, Some(42));
        assert_eq!(next.email, base.email);
        assert!(base.patched(&serde_json::json!({"acess_ttl": 1})).unwrap_err().contains("unknown config field"));
        assert!(base.patched(&serde_json::json!({"compression": "sometimes"})).is_err());
        assert!(base.patched(&serde_json::json!([1])).is_err());
    }
}
