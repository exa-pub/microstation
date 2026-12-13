//! Voice subsystem of MicroStation (protocol + glue, no hardware drivers).
//!
//! See `README.md` for the API tour and the wiring on a half-duplex board.
#![no_std]
// (one exception: handing a call's receive side to the platform, `call::Stream`)
#![deny(unsafe_code)]

extern crate alloc;
#[cfg(any(feature = "std", test))]
extern crate std;

pub mod call;
pub mod connect;
pub mod dictation;
pub mod downlink;
pub mod harness;
pub mod http1;
pub mod json;
pub mod net;
pub mod pbstream;
pub mod playout;
pub mod realtime;
pub mod sha1;
pub mod tts;
pub mod turnlog;
pub mod ws;

pub use net::{AuthProvider, Clock, Connector, PlainRx, Rng, RxOffload, Target, Url};
