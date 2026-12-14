//! TLS 1.3 application traffic with ChaCha20-Poly1305, after a handshake done elsewhere (the
//! station's MbedTLS): the record layer of RFC 8446 §5 for one suite,
//! `TLS_CHACHA20_POLY1305_SHA256`, given the two application traffic secrets.
//!
//! * [`Reader`]: received records are **opened in place as their bytes arrive**, in whatever
//!   pieces the transport hands over (a TCP segment in the radio's frame): the record header
//!   is parsed across pieces, each piece is decrypted where it lies with the keystream
//!   positioned by its offset in the record and absorbed into the record's Poly1305 tag in
//!   the same pass ([`Open`]), and the plaintext is handed up at once. **The tag is checked**
//!   when it arrives; nothing that ends something (a record's last data byte, a short record,
//!   a clean end) is handed up before it ([`rx`]). Short records are gathered whole; see
//!   [`rx`] for the content-type policy. NewSessionTickets are handed up
//!   ([`ticket`]: parsed, the resumption PSK; [`ticket::Store`] keeps them per host),
//!   KeyUpdate applied (and reported when the peer asks for ours), alerts end the connection.
//! * [`Writer`]: records sealed whole with their tag; KeyUpdate, close_notify.
//! * [`keys`]: HKDF-Expand-Label, key/IV of a traffic secret, the next generation, nonces.
//!
//! No allocation; a [`Reader`] is about 1.4 kB (its buffer for short records), a [`Writer`] 90 B.
#![no_std]

pub mod keys;
pub mod rx;
pub mod ticket;
pub mod tx;

pub use keys::{expand_label, Direction, Secret};
pub use rx::{Error, Open, Out, Pre, Reader, Stats, ALERT_BAD_RECORD_MAC, MAX_TICKETS, SMALL};
pub use tx::{Writer, MAX_CONTENT, OVERHEAD};

#[cfg(test)]
mod tests;
