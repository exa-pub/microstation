//! What the crate needs from the board and from the station (consumer-defined interfaces):
//! microphone and speaker streams with lease semantics, a blob cache, a wall clock, the way
//! out to the UI, and a small capability descriptor. Plus the adapters that let one signed-in
//! [`grokclient::session::Session`] serve the traits of `grokvoice`.
//!
//! Nothing here is `Send`: everything lives on the executor that polls
//! [`crate::Conversations::run`].

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

use grokclient::http::Connector;
use grokclient::session::{Session, TokenStore};

pub use audiokit::turn::Duplex;

/// Why an audio device could not be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioError {
    /// Something else holds the device, or — on a half-duplex board — the other direction is
    /// open. Trying again a little later is reasonable.
    Busy,
    /// The sample rate (or the device itself) is not available.
    Unsupported,
    /// The lease was taken away or the driver failed.
    Lost,
}

/// The microphone. A lease is taken with [`AudioIn::acquire`] and given back by dropping the
/// stream (also when a future that holds it is dropped: release must not need an `await`).
pub trait AudioIn {
    type Stream<'m>: MicStream
    where
        Self: 'm;

    /// Sample rates the microphone can capture at (the Core2's PDM microphone: `[16000]`).
    fn rates(&self) -> &[u32];

    /// Takes the microphone at `rate` (one of [`AudioIn::rates`]), mono PCM16. May take a
    /// moment (on a half-duplex board the I2S bus is re-clocked: the lease switch latency).
    /// Refused with [`AudioError::Busy`] while the speaker is open on a half-duplex board.
    async fn acquire(&self, rate: u32) -> Result<Self::Stream<'_>, AudioError>;
}

/// An open microphone.
pub trait MicStream {
    /// Waits for captured audio and copies up to `buf.len()` samples; returns how many
    /// (at least one). **Cancel-safe**: a dropped `read` has consumed nothing. The driver
    /// drops the oldest audio if it is not read fast enough.
    async fn read(&mut self, buf: &mut [i16]) -> Result<usize, AudioError>;

    /// This stream holds speech that was recorded before it was handed out and has not been
    /// read yet (a station that buffers what the user says while a call is being set up
    /// hands the call a stream that starts with that speech). While it does, a call does not
    /// greet: the caller is already talking, the server just has not heard it yet.
    fn speech_pending(&self) -> bool {
        false
    }

    /// Asks the stream to prepare a call's uplink itself from here on — the work of
    /// [`callaudio::MicPath`], frame by frame, where the platform has the time for it (a core
    /// that does not carry the network) — and to hand out the result with
    /// [`MicStream::read_wire`] instead of samples. `new_call`: the first stream of a call
    /// that is asked (the path's detector starts anew). Returns whether it does; default:
    /// no, the call works on the samples itself.
    fn wire(&mut self, _new_call: bool) -> bool {
        false
    }

    /// After [`MicStream::wire`] returned `true`: waits for the next frame of 20 ms, puts
    /// its characters into `out` (1.4 kB are enough) and says what it is. **Cancel-safe**
    /// like `read`.
    #[allow(async_fn_in_trait)]
    async fn read_wire(&mut self, _out: &mut [u8]) -> Result<callaudio::WireFrame, AudioError> {
        Err(AudioError::Unsupported)
    }

    /// The samples as the microphone delivers them, without the level control a platform
    /// may put in front of a stream (an automatic gain for listeners that need speech at a
    /// normal level, like a call's server). A dictation asks for this: a gain that moves
    /// while the recording runs moves the room's noise with it, and the detector of the end
    /// of speech then takes the louder room for more speech (seen on the device: a quiet
    /// speaker's dictation ended three seconds late). Default: nothing to switch off.
    fn raw(&mut self) {}
}

/// The speaker. Same lease rules as [`AudioIn`].
pub trait AudioOut {
    type Stream<'m>: SpeakerStream
    where
        Self: 'm;

    /// Sample rates the speaker can play at (24000 preferred; 16000 is resampled to).
    fn rates(&self) -> &[u32];

    /// Takes the speaker at `rate`. Refused with [`AudioError::Busy`] while the microphone is
    /// open on a half-duplex board.
    async fn acquire(&self, rate: u32) -> Result<Self::Stream<'_>, AudioError>;
}

/// An open speaker.
pub trait SpeakerStream {
    /// Queues samples for playback, waiting while the driver's queue is full — this is what
    /// paces playback, so the queue should be short (20–60 ms).
    async fn write(&mut self, samples: &[i16]) -> Result<(), AudioError>;

    /// Drops what is queued and not yet audible (the user interrupted).
    fn flush(&mut self) {}

    /// Waits until everything queued has been played (before the lease is given back for the
    /// microphone on a half-duplex board).
    async fn drain(&mut self) {}
}

/// A small persistent key → bytes store (the station backs it with the flash file system).
/// Used for decoded avatar pictures: a few kB per entry, keys are short ASCII names.
pub trait BlobCache {
    /// Copies the blob stored under `key` into `buf` and returns its length; `None` if there
    /// is none (or it does not fit).
    async fn get(&self, key: &str, buf: &mut [u8]) -> Option<usize>;
    /// Stores (replaces) a blob. `false`: not stored; the caller carries on without the cache.
    async fn put(&self, key: &str, data: &[u8]) -> bool;
}

/// No cache: every picture is fetched again after a restart.
pub struct NoBlobs;

impl BlobCache for NoBlobs {
    async fn get(&self, _key: &str, _buf: &mut [u8]) -> Option<usize> {
        None
    }

    async fn put(&self, _key: &str, _data: &[u8]) -> bool {
        false
    }
}

/// Wall-clock time ("3 min ago", the expiry of a voice secret, the call record).
pub trait Clock {
    /// Unix time in milliseconds, `None` while the device does not know the time.
    fn unix_ms(&self) -> Option<u64>;

    /// Local time minus UTC in minutes, for the time separators of a transcript
    /// ("Today 4:11 AM"). Default: UTC.
    fn utc_offset_minutes(&self) -> i32 {
        0
    }
}

/// The time as the signed-in session knows it: the device clock corrected by the server's
/// `Date` headers. The recommended [`Clock`].
pub struct SessionClock<'s, 'a, C: Connector, T: TokenStore>(pub &'s Session<'a, C, T>);

impl<C: Connector, T: TokenStore> Clock for SessionClock<'_, '_, C, T> {
    fn unix_ms(&self) -> Option<u64> {
        self.0.time().now_ms()
    }
}

/// What the board can do, as far as conversations care.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoardCaps {
    /// Whether microphone and speaker can be open together: [`Duplex::Half`] on the Core2
    /// (turn-based calls), [`Duplex::FullNoAec`] on the ES8311 board, [`Duplex::Full`] with a
    /// headset or an echo canceller.
    pub duplex: Duplex,
    /// [`Duplex::FullNoAec`]: calibrated speaker-to-microphone coupling in dB, if known
    /// (`audiokit::turn::TurnConfig::initial_coupling_db`).
    pub coupling_db: Option<i8>,
}

impl BoardCaps {
    /// The M5Stack Core2: half-duplex.
    pub const HALF_DUPLEX: BoardCaps = BoardCaps {
        duplex: Duplex::Half,
        coupling_db: None,
    };
    /// A board with a codec and no echo canceller (Waveshare ESP32-S3 e-paper).
    pub const FULL_DUPLEX_NO_AEC: BoardCaps = BoardCaps {
        duplex: Duplex::FullNoAec,
        coupling_db: None,
    };
}

/// Things the station does that are not view-model updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceEvent {
    /// Unread messages over all bots changed: goes into `uimodel::HomeModel::unread`.
    Unread(u16),
    /// A bot other than the one on screen has a new message (a chime, waking the screen).
    NewMessage {
        /// Bot handle.
        bot: u32,
    },
    /// Microphone / speaker activity: goes into `uimodel::Status::audio`.
    Audio(uimodel::AudioState),
    /// A voice call began or ended (keep the screen on, keep other audio users away).
    CallActive(bool),
    /// Whether the backend answers, as far as this crate can tell: goes into
    /// `uimodel::Status::cloud` (`false` after failed requests, `true` after the next success).
    Reachable(bool),
    /// The session is gone (revoked or signed out elsewhere): show the sign-in screen.
    NeedsLogin,
    /// The bot has answered a message that was sent with
    /// [`crate::Conversations::send_voice`]: read this out. One for each finished message of
    /// the bot that follows, as it comes; `text` is that message as plain text (markdown
    /// markers removed, at most `Config::spoken_reply_bytes`).
    SpokenReply {
        /// Bot handle.
        bot: u32,
        text: String,
    },
}

/// What comes out of [`crate::Conversations`].
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    /// A view-model update: feed it to `ui_touch_rect::Ui::handle(Event::Model(..))`.
    Ui(uimodel::Model),
    /// Something for the station itself.
    Service(ServiceEvent),
}

/// The way out: to the UI task and the station. Implemented by the station, typically over
/// the bounded internal-RAM channel that carries view-models to the UI core.
pub trait Outbox {
    /// Hands over one output, in order. `Err(out)`: no room right now — the output is kept
    /// and offered again after [`Outbox::ready`].
    // Handing the output back is the point of the error.
    #[allow(clippy::result_large_err)]
    fn try_send(&self, out: Output) -> Result<(), Output>;
    /// Completes when [`Outbox::try_send`] may succeed again.
    async fn ready(&self);
    /// Current audio levels, 0..=100 each, about 20 times a second while dictating or in a
    /// call. Lossy: drop it if there is no room (as `uimodel::Model::AudioLevel`).
    fn level(&self, mic: u8, speaker: u8);
}

/// Everything the board and the station provide, in one bundle.
pub trait Platform {
    type Mic: AudioIn;
    type Speaker: AudioOut;
    type Blobs: BlobCache;
    type Clock: Clock;
    type Out: Outbox;

    fn mic(&self) -> &Self::Mic;
    fn speaker(&self) -> &Self::Speaker;
    fn blobs(&self) -> &Self::Blobs;
    fn clock(&self) -> &Self::Clock;
    fn out(&self) -> &Self::Out;
    fn caps(&self) -> BoardCaps;
}

/// A [`Platform`] made of references to its parts.
pub struct Parts<'p, M, S, B, K, O> {
    pub mic: &'p M,
    pub speaker: &'p S,
    pub blobs: &'p B,
    pub clock: &'p K,
    pub out: &'p O,
    pub caps: BoardCaps,
}

impl<M: AudioIn, S: AudioOut, B: BlobCache, K: Clock, O: Outbox> Platform
    for Parts<'_, M, S, B, K, O>
{
    type Mic = M;
    type Speaker = S;
    type Blobs = B;
    type Clock = K;
    type Out = O;

    fn mic(&self) -> &M {
        self.mic
    }

    fn speaker(&self) -> &S {
        self.speaker
    }

    fn blobs(&self) -> &B {
        self.blobs
    }

    fn clock(&self) -> &K {
        self.clock
    }

    fn out(&self) -> &O {
        self.out
    }

    fn caps(&self) -> BoardCaps {
        self.caps
    }
}

// --- adapters for grokvoice ----------------------------------------------------------------------

/// Lets a signed-in [`Session`] serve `grokvoice::AuthProvider`: the header set of a user RPC
/// for grokvoice's own transports (`TranscribeAudio`, TTS).
///
/// `grokvoice` asks for headers synchronously, a fresh token may need a network round trip:
/// call [`SessionAuth::refresh`] before starting an operation (and again before a request
/// that is sent much later, such as the upload at the end of a unary dictation), then pass
/// `&auth` as the provider.
pub struct SessionAuth<'s, 'a, C: Connector, T: TokenStore> {
    session: &'s Session<'a, C, T>,
    headers: RefCell<Vec<(&'static str, String)>>,
}

impl<'s, 'a, C: Connector, T: TokenStore> SessionAuth<'s, 'a, C, T> {
    pub fn new(session: &'s Session<'a, C, T>) -> Self {
        Self {
            session,
            headers: RefCell::new(Vec::new()),
        }
    }

    /// Takes a fresh header set from the session (refreshing the access token first if it is
    /// about to expire).
    pub async fn refresh(&self) -> grokclient::Result<()> {
        let mut headers = self.session.user_headers("application/proto").await?;
        // The transport adds these itself.
        headers.retain(|(name, _)| {
            !matches!(
                *name,
                "content-type" | "connect-protocol-version" | "host" | "content-length"
            )
        });
        *self.headers.borrow_mut() = headers;
        Ok(())
    }

    /// `true` once [`SessionAuth::refresh`] has succeeded.
    pub fn is_ready(&self) -> bool {
        !self.headers.borrow().is_empty()
    }
}

impl<C: Connector, T: TokenStore> grokvoice::AuthProvider for &SessionAuth<'_, '_, C, T> {
    fn request_headers(&mut self, emit: &mut dyn FnMut(&str, &str)) {
        for (name, value) in self.headers.borrow().iter() {
            emit(name, value);
        }
    }
}

/// `grokclient`'s random source as `grokvoice::Rng` (WebSocket key and masks).
pub struct VoiceRng<'a>(pub &'a dyn grokclient::session::Rng);

impl grokvoice::Rng for VoiceRng<'_> {
    fn fill(&mut self, buf: &mut [u8]) {
        self.0.fill(buf)
    }
}

/// A [`Clock`] as `grokvoice::Clock` (0 = unknown).
pub struct VoiceClock<'k, K: Clock>(pub &'k K);

impl<K: Clock> grokvoice::Clock for VoiceClock<'_, K> {
    fn unix_millis(&self) -> u64 {
        self.0.unix_ms().unwrap_or(0)
    }
}
