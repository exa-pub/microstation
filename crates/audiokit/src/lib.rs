//! Portable voice DSP for MicroStation.
//!
//! Everything here is streaming, works on `i16` mono PCM, keeps tiny state and never allocates
//! (the only exceptions are [`clip::ClipDecoder`], which boxes its decoder state, and the
//! optional [`synth`] test-signal generators). Large buffers always come from the caller, so
//! they can live in PSRAM. Lookup tables are `static` (flash). No `f64` anywhere.
//!
//! | Module | What |
//! |---|---|
//! | [`resample`] | Polyphase FIR resamplers for the fixed ratios the station needs |
//! | [`filter`] | DC blocker / high-pass, biquad |
//! | [`level`] | RMS / peak, a level meter for the UI |
//! | [`dynamics`] | AGC, limiter, soft clip |
//! | [`volume`] | Speaker volume curve (up to +12 dB) and the look-ahead limiter behind it |
//! | [`vad`] | Voice activity detection (end of utterance, barge-in) |
//! | [`turn`] | Turn manager for calls: half-duplex and full-duplex without AEC |
//! | [`aec`] | Acoustic echo canceller for full-duplex calls (MDF + residual echo suppression) |
//! | [`playout`] | Bounded jitter / playout buffer over caller-supplied storage |
//! | [`wav`], [`pcm`], [`b64`] | WAV reader/writer, PCM byte conversion, streaming base64 |
//! | [`clip`] | One decoder for TTS clips: WAV, and MP3 with the `mp3` feature |
//! | [`synth`] | Speech-like test signals (feature `synth`) |
//!
//! How the pieces go together for a call on a half-duplex board with a 16 kHz microphone (the
//! call itself is 24 kHz):
//!
//! ```
//! use audiokit::filter::DcBlocker;
//! use audiokit::playout::{Playout, PlayoutConfig};
//! use audiokit::resample::Resampler;
//! use audiokit::turn::{Duplex, MicAction, TurnConfig, TurnEvent, TurnManager};
//!
//! let mut hpf = DcBlocker::new(16_000, 80);
//! let mut turn = TurnManager::new(TurnConfig::new(Duplex::Half, 16_000));
//! let mut to_call = Resampler::new(16_000, 24_000).unwrap();
//! let mut storage = [0i16; 4800]; // on the device: seconds of audio, in PSRAM
//! let mut playout = Playout::new(&mut storage[..], PlayoutConfig::default());
//! turn.start(0);
//!
//! // Every microphone block (here 10 ms):
//! let mut mic = [0i16; 160];
//! hpf.process(&mut mic);
//! if turn.mic(10, &mut mic) != MicAction::Drop {
//!     let mut call = [0i16; 240];
//!     let (_, n) = to_call.process(&mic, &mut call);
//!     // base64-encode call[..n] and send it
//!     assert_eq!(n, 240);
//! }
//!
//! // Reply audio arrives from the network:
//! turn.bot_audio(20);
//! playout.push(&[0i16; 480]);
//! // ... and the server says the reply is complete:
//! turn.bot_done(40);
//! playout.end_of_stream();
//!
//! // Every speaker block:
//! let mut spk = [0i16; 240];
//! playout.pop(&mut spk);
//! turn.playback(50, playout.len(), playout.is_idle(), playout.level());
//!
//! // React to what the turn manager decided:
//! while let Some(event) = turn.poll() {
//!     match event {
//!         TurnEvent::State(_) => { /* UI; switch the board between microphone and speaker */ }
//!         TurnEvent::Interrupt(_) => playout.flush(), // and cancel the response
//!         TurnEvent::PlaybackDone => { /* tell the server (server-run calls) */ }
//!         _ => { /* the end of the user's turn: see `turn` */ }
//!     }
//! }
//! assert!(!turn.mic_wanted()); // the reply is still playing
//! ```
#![no_std]
// The echo canceller uses the FPU's fused multiply-add on the ESP32 (nightly `esp` toolchain).
#![cfg_attr(target_arch = "xtensa", feature(core_float_math))]
// No unsafe code. The one exception is the `link_section` attribute that the `ram-hot` feature
// puts on the resampler loop (the compiler counts it as unsafe).
#![cfg_attr(not(feature = "ram-hot"), forbid(unsafe_code))]
#![cfg_attr(feature = "ram-hot", deny(unsafe_code))]

extern crate alloc;
#[cfg(any(test, feature = "std"))]
extern crate std;

pub mod aec;
pub mod b64;
pub mod barge;
pub mod clip;
pub mod dynamics;
pub mod filter;
pub mod level;
pub mod pcm;
pub mod playout;
pub mod resample;
#[cfg(feature = "synth")]
pub mod synth;
pub mod turn;
pub mod vad;
pub mod volume;
pub mod wav;
