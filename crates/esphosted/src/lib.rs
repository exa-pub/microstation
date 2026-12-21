//! The host side of ESP-Hosted without I/O: what goes over the transport between the host
//! (the ESP32-P4) and the slave that is its WiFi (an ESP32-C6).
//!
//! * [`frame`]: the 12-byte header, its checksum, the frames of one read;
//! * [`init`]: the start-up handshake on the PRIV interface;
//! * [`serial`]: the control path's endpoint TLVs and fragments;
//! * [`rpc`]: the RPC messages of a station, on [`pb`], a minimal protobuf.
//!
//! The SDIO registers and the tasks that move the frames are the firmware's (`firmware/esphost`).
#![no_std]

extern crate alloc;

pub mod frame;
pub mod init;
pub mod pb;
pub mod rpc;
pub mod serial;

#[cfg(test)]
mod tests;
