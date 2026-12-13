//! The seam for voice (spec §4.7): the backend's part of a voice call is one unary RPC that
//! mints a short-lived secret; the audio itself flows over a WebSocket to another host and is
//! the business of `crates/grokvoice`.
//!
//! What that crate needs from here: [`Session::mint_voice_call_secret`], a valid access token
//! and the user header profile for its own transports ([`Session::access_token`],
//! [`Session::user_headers`]), and the generic calls [`Session::unary`] /
//! [`Session::unary_streamed`] (`TranscribeAudio` with a WAV streamed from PSRAM,
//! `TextToSpeech`, `VoiceCallHarnessSession`, ...).

use alloc::format;
use alloc::string::String;

use embassy_time::Duration;
use grokpb::aiserver::v1 as pb;

use crate::connect::{CallMeta, CallOpts};
use crate::error::Error;
use crate::http::Connector;
use crate::session::{uuid_v4, Rng, Session, TokenStore};

/// A failed mint: the error and, if the server named one, the refusal reason from the
/// `x-grok-bot-refusal` response header (`voice_mint_<reason>[_<http>]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintError {
    pub error: Error,
    pub refusal: Option<String>,
}

/// `call-<uuidv4>`: the id a client gives a new call.
pub fn new_call_id(rng: &dyn Rng) -> String {
    format!("call-{}", uuid_v4(rng))
}

impl<C: Connector, T: TokenStore> Session<'_, C, T> {
    /// `GrokBotService/MintSandVoiceCallSecret` (deadline 15 s). Mint again for every dial,
    /// with `attempt` incremented. The response holds secrets: never log it.
    pub async fn mint_voice_call_secret(
        &self,
        request: &pb::MintSandVoiceCallSecretRequest,
    ) -> Result<pb::MintSandVoiceCallSecretResponse, MintError> {
        let opts = CallOpts {
            timeout: Some(Duration::from_secs(15)),
            capture: "x-grok-bot-refusal",
            ..CallOpts::default()
        };
        let mut meta = CallMeta::default();
        self.unary_with(
            pb::grok_bot_service::MINT_SAND_VOICE_CALL_SECRET,
            request,
            &opts,
            &mut meta,
        )
        .await
        .map_err(|error| MintError {
            error,
            refusal: meta.captured.take(),
        })
    }
}
