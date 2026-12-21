//! The network core's hot code: the station's IPv4 on the radio ([`ip`]: every received frame,
//! ARP, DHCP, DNS, ping), its own TCP ([`tcp`]), and the TLS reader of our own record layer that
//! opens a call's records in the radio's frames on the APP core ([`reader`]).
//!
//! It is a crate of its own for its optimisation level: everything generic is compiled in the
//! crate that names the concrete types, and in the firmware crate that is `opt-level = "z"`.
//! Here the receive loop and our TCP's connections are instantiated at the default `"s"`
//! (firmware/Cargo.toml).
#![no_std]

extern crate alloc;

pub mod ip;
pub mod radio;
pub mod reader;
pub mod tcp;

/// Runs the station's network for good (`ip::run`).
pub async fn run(iface: radio::Interface) -> ! {
    ip::run(iface).await
}
