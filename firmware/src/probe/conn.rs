//! The instruments on one connection's socket, for a TLS session (`net::tls`'s `Tcp`):
//! the timeline trace's socket reads and TLS records, the handshake's profile ([`HsProf`]) and,
//! for the watched connection, the `NET` counters ([`super::netstat`]).
use netrun::tcp::{Error, Socket};

use super::hsprof::HsProf;

/// What a TLS session's socket carries along.
pub struct Conn {
    /// This connection is the one `netstat` counts.
    watched: bool,
    sniff: TlsSniff,
}

impl Conn {
    pub fn new(sock: &Socket, host: &str) -> Conn {
        Conn {
            watched: super::netstat::watch(host),
            sniff: TlsSniff {
                port: sock.local_port(),
                ..TlsSniff::default()
            },
        }
    }

    /// The socket's local port: what the trace's records name a connection by.
    pub fn port(&self) -> u16 {
        self.sniff.port
    }

    /// Where the handshake's time goes.
    pub fn prof(&mut self) -> &mut HsProf {
        &mut self.sniff.prof
    }

    pub async fn read(&mut self, sock: &mut Socket, buf: &mut [u8]) -> Result<usize, Error> {
        let (t, fill) = (tracehook::now(), sock.recv_queue());
        let (state, began) = (self.sniff.prof.now_state(), embassy_time::Instant::now());
        let r = if self.watched {
            super::netstat::read(sock, buf).await
        } else {
            sock.read(buf).await
        };
        if let Ok(n) = r {
            self.sniff.prof.io(false, state, began, n);
            if t != 0 {
                tracehook::ev(
                    tracehook::kind::SOCK_READ,
                    self.sniff.port,
                    n as u32,
                    fill as u32,
                    tracehook::since(t),
                );
            }
            self.sniff.feed(&buf[..n]);
        }
        r
    }

    pub async fn write(&mut self, sock: &mut Socket, buf: &[u8]) -> Result<usize, Error> {
        let (state, began) = (self.sniff.prof.now_state(), embassy_time::Instant::now());
        let r = if self.watched {
            super::netstat::write(sock, buf).await
        } else {
            sock.write(buf).await
        };
        if let Ok(n) = r {
            self.sniff.prof.io(true, state, began, n);
        }
        r
    }
}

/// Finds the TLS record boundaries in the bytes a session reads from its socket, for
/// the timeline trace (`super::trace`): the header of a record seen, its last byte handed over
/// (MbedTLS asks for a record's missing bytes exactly, then opens it at once).
#[derive(Default)]
struct TlsSniff {
    port: u16,
    hdr: [u8; 5],
    have: usize,
    left: u32,
    len: u32,
    /// Where the handshake's time goes (`hsprof`).
    prof: HsProf,
}

impl TlsSniff {
    fn feed(&mut self, mut data: &[u8]) {
        use tracehook::{ev, kind};
        while !data.is_empty() {
            if self.left == 0 {
                self.hdr[self.have] = data[0];
                self.have += 1;
                data = &data[1..];
                if self.have == 5 {
                    self.have = 0;
                    self.len = u32::from(u16::from_be_bytes([self.hdr[3], self.hdr[4]]));
                    self.left = self.len;
                    ev(
                        kind::TLS_HDR,
                        self.port,
                        self.len,
                        u32::from(self.hdr[0]),
                        0,
                    );
                }
            } else {
                let n = (self.left as usize).min(data.len());
                self.prof
                    .sniff(self.hdr[0], &data[..n], self.left == self.len);
                self.left -= n as u32;
                data = &data[n..];
                if self.left == 0 {
                    ev(
                        kind::TLS_REC,
                        self.port,
                        self.len,
                        u32::from(self.hdr[0]),
                        0,
                    );
                }
            }
        }
    }
}

/// A connection to `host` is open: which host it goes to, for the trace (`tracehook::kind::CONN`).
pub fn dialed(sock: &Socket, host: &str) {
    let port = sock.local_port();
    let which = match host {
        "api.x.ai" => 1,
        h if h.starts_with("api") => 2,
        "speed.cloudflare.com" => 3,
        _ => 0,
    };
    tracehook::ev(tracehook::kind::CONN, port, which, 0, 0);
}
