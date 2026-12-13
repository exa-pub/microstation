//! Conversation controllers of MicroStation. See the crate README.
#![no_std]
#![allow(async_fn_in_trait)]

extern crate alloc;
#[cfg(any(feature = "std", test))]
extern crate std;

pub mod avatar;
mod bots;
mod chat;
mod cmds;
pub mod config;
mod ctx;
mod facade;
mod micpath;
pub mod platform;
mod roster;
mod rows;
mod sync;
mod voice;

pub use config::{AvatarConfig, CallConfig, Config, DictationConfig};
pub use ctx::{Conversations, Mem, MemPool, MemUse};
pub use grokvoice::dictation::DictationPath;
pub use micpath::{MicPath, WireFrame};
pub use platform::{
    AudioError, AudioIn, AudioOut, BlobCache, BoardCaps, Clock, Duplex, MicStream, NoBlobs, Outbox,
    Output, Parts, Platform, ServiceEvent, SessionAuth, SessionClock, SpeakerStream, VoiceClock,
    VoiceRng,
};
