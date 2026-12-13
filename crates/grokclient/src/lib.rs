//! Portable Grok Bot protocol client. See the crate README.
#![no_std]
#![allow(async_fn_in_trait)]

extern crate alloc;
#[cfg(any(feature = "std", test))]
extern crate std;

pub mod chats;
pub mod computer;
pub mod connect;
pub mod error;
pub mod fetch;
pub mod http;
pub mod json;
pub mod pbstream;
pub mod session;
pub mod skills;
pub mod stream;
mod sync;
pub mod time;
pub mod transcript;
pub mod voice;

#[cfg(test)]
mod fuzz_tests;
#[cfg(test)]
mod testutil;

pub use error::{Code, ConnectError, Error, ProtocolError, Result};
pub use grokpb;
