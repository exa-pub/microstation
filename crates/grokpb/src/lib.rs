//! Shared wire types of the Grok Bot protocol for the M5Stack firmware and the `fakegrok`
//! emulator.
//!
//! * [`aiserver`]: prost messages of package `aiserver.v1` (trimmed, see `proto/` at the project
//!   root; original message names and field numbers) plus one module per service holding the
//!   Connect URL path of every method.
//! * [`connect`]: pure helpers of the Connect protocol: 5-byte envelopes (encoder, incremental
//!   zero-copy parser, buffering decoder), end-of-stream trailers, error JSON, code mapping.
//! * [`checksum`]: the `x-cursor-checksum` header (client side: build; server side: verify).
//! * [`b64`]: the small base64 codec the helpers need.
//! * [`agent`] (feature `agent-json`, needs `std`): `agent.v1` exec messages with serde impls
//!   following the proto3 JSON mapping. They only ever travel as JSON.
//!
//! The generated code in `src/gen` is checked in; regenerate it with
//! `cargo run --manifest-path crates/grokpb/xtask/Cargo.toml` (pure Rust, no `protoc`).
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(any(feature = "std", test))]
extern crate std;

pub mod b64;
pub mod checksum;
pub mod connect;

/// Package `aiserver.v1`.
pub mod aiserver {
    #[allow(clippy::all, clippy::pedantic, missing_docs)]
    #[rustfmt::skip]
    pub mod v1 {
        include!("gen/aiserver.v1.rs");
    }
}

/// Package `agent.v1`: the exec messages carried as JSON inside the computer channel.
#[cfg(feature = "agent-json")]
pub mod agent {
    #[allow(clippy::all, clippy::pedantic, missing_docs)]
    #[rustfmt::skip]
    pub mod v1 {
        // The pbjson output expects the std prelude.
        #[allow(unused_imports)]
        use std::{format, prelude::v1::*};

        include!("gen/agent.v1.rs");
        include!("gen/agent.v1.serde.rs");
    }
}

pub use prost;
pub use prost::Message;
pub use prost_types;

/// Fully qualified protobuf type names used as Connect error-detail types.
pub mod type_names {
    /// Detail of every explained server error.
    pub const ERROR_DETAILS: &str = "aiserver.v1.ErrorDetails";
    /// Detail of the `failed_precondition` answer for a computer removed from the account.
    pub const COMPUTER_REMOVED: &str = "aiserver.v1.GrokBotUserComputerRemovedDetail";
}

/// Fixed values of the request-header profiles (protocol spec §2.5).
pub mod profile {
    use alloc::format;
    use alloc::string::String;

    /// Desktop version whose protocol these definitions follow.
    pub const PROTOCOL_VERSION: &str = "1.9.0";
    pub const CLIENT_TYPE: &str = "sand";
    pub const CLIENT_APP: &str = "grok-bot-desktop";
    pub const CLIENT_SOURCE: &str = "sand-desktop";
    pub const BOX_NAMESPACE: &str = "prod";
    /// `User-Agent` of `/auth/login_intent` and `/auth/poll`.
    pub const AUTH_USER_AGENT: &str = "undici";
    /// `User-Agent` of `/oauth/token`.
    pub const REFRESH_USER_AGENT: &str = "node";

    /// `User-Agent` of every RPC for a client that speaks `version` (`MAJOR.MINOR.PATCH`).
    pub fn rpc_user_agent(version: &str) -> String {
        format!(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Sand/{version} Safari/537.36"
        )
    }
}
