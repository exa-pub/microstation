//! The station's own IPv4 client: TCP with no buffer of its own on the receive side, and the
//! little else a client needs (ARP, a DHCP client, DNS lookups, ping replies). No I/O here.
//!
//! * [`wire`]: what a received Ethernet frame is ([`wire::classify`]); segments, datagrams, ARP
//!   packets and ping replies to send.
//! * [`Conn`]: one connection as a state machine without I/O (time in milliseconds from the
//!   caller). Received payload stays in the frame it came in and is handed to the reader from
//!   there ([`Conn::recv`] copies, [`Conn::recv_seg`] gives the frame).
//! * [`Neighbors`]: a few IPv4 → MAC entries, learnt from ARP packets seen on the link.
//! * [`dhcp::Client`]: the address, the gateway and the DNS servers, and the lease's renewal.
//! * [`dns::Lookup`]: a host's address from the DNS servers.
//!
//! The design, and why: `docs/decisions/receive-window.md`. The firmware's glue (radio, timers,
//! wakers): `firmware/netrun/src/tcp.rs`.
#![no_std]

extern crate alloc;

mod conn;
pub mod dhcp;
pub mod dns;
mod ring;
mod sendbuf;
pub mod wire;

pub use conn::{Config, Conn, Error, Frame, IoError, Seg, State, Stats, Wake, OOO_CAP, PARK_CAP};
pub use ring::Ring;

/// The deadline the timer task sleeps until, kept with the connections (under the same lock):
/// a change to a connection — a segment in, data written, the reader taking — can make a
/// timer due earlier (a delayed ACK 10 ms away, an RTO); whoever made it asks
/// [`Armed::wake_for`] and wakes the task, which then sleeps less. The task arms it in the
/// same critical section in which it reads the connections' [`Conn::poll_at`], so no change
/// falls between the two.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Armed(Option<u64>);

impl Armed {
    pub const fn new() -> Self {
        Self(None)
    }

    /// The task is going to sleep until `at` (ms).
    pub fn arm(&mut self, at: u64) {
        self.0 = Some(at);
    }

    /// The task is awake (it reads the connections before it sleeps again).
    pub fn disarm(&mut self) {
        self.0 = None;
    }

    /// Must the sleeping task wake, the connections' earliest deadline now being `earliest`?
    pub fn wake_for(&self, earliest: Option<u64>) -> bool {
        matches!((self.0, earliest), (Some(armed), Some(e)) if e < armed)
    }
}

/// Neighbours on the link: IPv4 address → MAC address, learnt from the ARP packets that pass
/// (requests and replies alike: every ARP packet names its sender).
#[derive(Default)]
pub struct Neighbors {
    entries: [Option<(wire::Ip, [u8; 6])>; 4],
    next: usize,
}

impl Neighbors {
    pub const fn new() -> Self {
        Self {
            entries: [None; 4],
            next: 0,
        }
    }

    pub fn get(&self, ip: wire::Ip) -> Option<[u8; 6]> {
        self.entries
            .iter()
            .flatten()
            .find(|(i, _)| *i == ip)
            .map(|(_, m)| *m)
    }

    pub fn learn(&mut self, ip: wire::Ip, mac: [u8; 6]) {
        if ip == [0; 4] {
            return;
        }
        if let Some(e) = self.entries.iter_mut().flatten().find(|(i, _)| *i == ip) {
            e.1 = mac;
            return;
        }
        self.entries[self.next] = Some((ip, mac));
        self.next = (self.next + 1) % self.entries.len();
    }

    pub fn clear(&mut self) {
        *self = Self::new();
    }
}
