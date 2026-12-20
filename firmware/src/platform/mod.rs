//! The generic half of the platform backend: `station::platform` traits implemented on esp-hal
//! and the board's devices. Nothing here knows which board it is (that is `crate::assemble`);
//! the network side is `crate::net`.
pub mod clock;
pub mod flash;
pub mod input;
pub mod kv;
pub mod sys;
pub mod update;
