//! A DHCPv4 client (RFC 2131) as a state machine without I/O: what to send and when, what a
//! server's answer means. Time in milliseconds from the caller.
//!
//! DISCOVER → OFFER → REQUEST → ACK gives a [`Lease`]. At T1 (half the lease unless the server
//! says otherwise) the lease is renewed with the server that gave it (unicast), from T2 (7/8)
//! with any server (broadcast); when it runs out it is gone and discovery starts again. A NAK
//! starts discovery again at once. [`Client::restart`] after the link comes up (another network,
//! perhaps); [`Client::stop`] when it goes down.
use crate::wire::Ip;

/// The client's port; servers answer from [`SERVER_PORT`].
pub const CLIENT_PORT: u16 = 68;
pub const SERVER_PORT: u16 = 67;
/// The most a message of ours takes (BOOTP's fixed part, the cookie and our options, padded to
/// the 300 bytes old relays want).
pub const MAX_MSG: usize = 300;

const COOKIE: [u8; 4] = [99, 130, 83, 99];
const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const ACK: u8 = 5;
const NAK: u8 = 6;

/// Retransmissions while discovering or requesting: 1, 2, 4, 4 … s.
const RETRY_MS: [u64; 3] = [1000, 2000, 4000];
/// REQUESTs for one offer before discovery starts again.
const REQUEST_TRIES: u8 = 4;
/// While renewing or rebinding a REQUEST goes out again after half the time left to the next
/// step, within these bounds (RFC 2131 4.4.5 says at least 60 s; shorter here, so that a lost
/// datagram costs less with the short leases of a test network).
const RENEW_RETRY_MIN_MS: u64 = 4000;
const RENEW_RETRY_MAX_MS: u64 = 60_000;

/// What a server gave: an address and how to reach the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lease {
    pub ip: Ip,
    pub prefix: u8,
    pub gateway: Option<Ip>,
    /// DNS servers: the first `n_dns`.
    pub dns: [Ip; 3],
    pub n_dns: u8,
    /// The server that gave it (renewals go there).
    pub server: Ip,
    /// Seconds.
    pub lease_s: u32,
}

impl Lease {
    pub fn dns(&self) -> &[Ip] {
        &self.dns[..usize::from(self.n_dns)]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// No link.
    Idle,
    Discovering,
    /// An offer of `ip` from `server` taken; REQUESTs sent so far.
    Requesting {
        server: Ip,
        ip: Ip,
        tries: u8,
    },
    Bound,
    Renewing,
    Rebinding,
}

/// A message to send: `len` bytes of UDP payload in the buffer given to [`Client::poll`], from
/// port 68 to `dst`:67 (255.255.255.255: broadcast; the source address is 0.0.0.0 unless the
/// client has a lease).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tx {
    pub len: usize,
    pub dst: Ip,
}

pub struct Client {
    mac: [u8; 6],
    state: State,
    lease: Option<Lease>,
    xid: u32,
    /// Transactions so far (each takes a new xid).
    seq: u32,
    /// Sends in the current state (the back-off).
    sent: u8,
    /// When to send next (or, bound, when T1 is).
    next_at: u64,
    t1_at: u64,
    t2_at: u64,
    end_at: u64,
    /// Leases renewed (or rebound) so far.
    pub renewals: u32,
}

impl Client {
    /// `seed`: a random number (the transaction ids).
    pub const fn new(mac: [u8; 6], seed: u32) -> Self {
        Self {
            mac,
            state: State::Idle,
            lease: None,
            xid: seed,
            seq: 0,
            sent: 0,
            next_at: 0,
            t1_at: 0,
            t2_at: 0,
            end_at: 0,
            renewals: 0,
        }
    }

    /// The lease in force, if any.
    pub fn lease(&self) -> Option<Lease> {
        self.lease
    }

    /// Start over (the link has come up): the lease goes, discovery begins at once.
    pub fn restart(&mut self, now: u64) {
        self.lease = None;
        self.enter(State::Discovering, now);
    }

    /// The link is down: no lease, nothing to send.
    pub fn stop(&mut self) {
        self.lease = None;
        self.state = State::Idle;
    }

    /// Renew now, as if T1 had come (bring-up: a lease of hours renewed on the bench).
    pub fn renew_now(&mut self, now: u64) {
        if self.state == State::Bound {
            self.t1_at = now;
        }
    }

    /// When [`Client::poll`] has something to do.
    pub fn poll_at(&self) -> Option<u64> {
        match self.state {
            State::Idle => None,
            State::Bound => Some(self.t1_at),
            State::Renewing => Some(self.next_at.min(self.t2_at)),
            State::Rebinding => Some(self.next_at.min(self.end_at)),
            _ => Some(self.next_at),
        }
    }

    fn enter(&mut self, state: State, now: u64) {
        self.state = state;
        self.sent = 0;
        self.next_at = now;
        // a new transaction (the REQUEST for an offer, and rebinding, go on with theirs)
        if matches!(state, State::Discovering | State::Renewing) {
            self.seq = self.seq.wrapping_add(1);
            self.xid = self.xid.wrapping_mul(1_103_515_245).wrapping_add(12_345) ^ self.seq;
        }
    }

    /// The timers: a message to send into `out` (at least [`MAX_MSG`] bytes), if one is due.
    pub fn poll(&mut self, now: u64, out: &mut [u8]) -> Option<Tx> {
        // the lease's own times first: they change the state
        loop {
            match self.state {
                State::Bound if now >= self.t1_at => self.enter(State::Renewing, now),
                State::Renewing if now >= self.t2_at => self.enter(State::Rebinding, now),
                State::Rebinding if now >= self.end_at => self.restart(now),
                _ => break,
            }
        }
        if self.state == State::Idle || self.state == State::Bound || now < self.next_at {
            return None;
        }
        let bcast = [255; 4];
        let (msg, ciaddr, req, dst) = match self.state {
            State::Discovering => (DISCOVER, [0; 4], None, bcast),
            State::Requesting { server, ip, tries } => {
                if tries >= REQUEST_TRIES {
                    self.enter(State::Discovering, now);
                    return self.poll(now, out);
                }
                self.state = State::Requesting {
                    server,
                    ip,
                    tries: tries + 1,
                };
                (REQUEST, [0; 4], Some((ip, server)), bcast)
            }
            State::Renewing => {
                let l = self.lease?;
                (REQUEST, l.ip, None, l.server)
            }
            State::Rebinding => (REQUEST, self.lease?.ip, None, bcast),
            State::Idle | State::Bound => return None,
        };
        let len = self.write(out, msg, ciaddr, req);
        self.sent = self.sent.saturating_add(1);
        self.next_at = now
            + match self.state {
                State::Renewing => retry_within(now, self.t2_at),
                State::Rebinding => retry_within(now, self.end_at),
                _ => RETRY_MS[usize::from(self.sent - 1).min(RETRY_MS.len() - 1)],
            };
        Some(Tx { len, dst })
    }

    /// A datagram from a server's port 67 to our port 68 (its UDP payload). `true` when the
    /// lease has changed (got, renewed with other terms, or lost).
    pub fn input(&mut self, msg: &[u8], now: u64) -> bool {
        let Some(m) = parse(msg) else {
            return false;
        };
        if m.xid != self.xid || m.chaddr != self.mac {
            return false;
        }
        let before = self.lease;
        match (self.state, m.kind) {
            (State::Discovering, OFFER) => {
                if let (Some(server), true) = (m.server, m.yiaddr != [0; 4]) {
                    self.enter(
                        State::Requesting {
                            server,
                            ip: m.yiaddr,
                            tries: 0,
                        },
                        now,
                    );
                }
            }
            (State::Requesting { .. } | State::Renewing | State::Rebinding, ACK) => {
                let Some(prefix) = m.prefix else {
                    return false;
                };
                let lease_s = m.lease_s.unwrap_or(3600);
                let server = m.server.or(self.lease.map(|l| l.server)).unwrap_or([0; 4]);
                self.lease = Some(Lease {
                    ip: m.yiaddr,
                    prefix,
                    gateway: m.router,
                    dns: m.dns,
                    n_dns: m.n_dns,
                    server,
                    lease_s,
                });
                let secs = |s: u32| u64::from(s) * 1000;
                // (an infinite lease, 0xffffffff, is renewed once in 68 years)
                self.end_at = now + secs(lease_s);
                self.t1_at = now + secs(m.t1_s.unwrap_or(lease_s / 2)).min(secs(lease_s));
                let t2 = m.t2_s.map_or(secs(lease_s) / 8 * 7, secs);
                self.t2_at = now + t2.min(secs(lease_s));
                self.t1_at = self.t1_at.min(self.t2_at);
                if matches!(self.state, State::Renewing | State::Rebinding) {
                    self.renewals += 1;
                }
                self.state = State::Bound;
            }
            (State::Requesting { .. } | State::Renewing | State::Rebinding, NAK) => {
                self.restart(now)
            }
            _ => {}
        }
        self.lease != before
    }

    /// A message of ours (the BOOTP fields, the cookie, the options) into `out`.
    fn write(&self, out: &mut [u8], msg: u8, ciaddr: Ip, req: Option<(Ip, Ip)>) -> usize {
        let o = &mut out[..MAX_MSG];
        o.fill(0);
        o[0] = 1; // BOOTREQUEST
        o[1] = 1; // Ethernet
        o[2] = 6;
        o[4..8].copy_from_slice(&self.xid.to_be_bytes());
        o[12..16].copy_from_slice(&ciaddr);
        o[28..34].copy_from_slice(&self.mac);
        o[236..240].copy_from_slice(&COOKIE);
        let mut i = 240;
        let mut opt = |code: u8, data: &[u8]| {
            o[i] = code;
            o[i + 1] = data.len() as u8;
            o[i + 2..i + 2 + data.len()].copy_from_slice(data);
            i += 2 + data.len();
        };
        opt(53, &[msg]);
        let mut id = [1; 7];
        id[1..].copy_from_slice(&self.mac);
        opt(61, &id);
        opt(57, &1500u16.to_be_bytes());
        // subnet mask, router, DNS servers, lease time, T1, T2
        opt(55, &[1, 3, 6, 51, 58, 59]);
        if let Some((ip, server)) = req {
            opt(50, &ip);
            opt(54, &server);
        }
        o[i] = 255;
        MAX_MSG
    }
}

fn retry_within(now: u64, deadline: u64) -> u64 {
    (deadline.saturating_sub(now) / 2).clamp(RENEW_RETRY_MIN_MS, RENEW_RETRY_MAX_MS)
}

/// A server's message, as far as the client cares.
struct Msg {
    kind: u8,
    xid: u32,
    yiaddr: Ip,
    chaddr: [u8; 6],
    server: Option<Ip>,
    prefix: Option<u8>,
    router: Option<Ip>,
    dns: [Ip; 3],
    n_dns: u8,
    lease_s: Option<u32>,
    t1_s: Option<u32>,
    t2_s: Option<u32>,
}

fn ip4(b: &[u8]) -> Ip {
    [b[0], b[1], b[2], b[3]]
}

fn u32_of(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn parse(b: &[u8]) -> Option<Msg> {
    // BOOTREPLY over Ethernet, the cookie
    if b.len() < 240 || b[0] != 2 || b[1] != 1 || b[2] != 6 || b[236..240] != COOKIE {
        return None;
    }
    let mut m = Msg {
        kind: 0,
        xid: u32_of(&b[4..]),
        yiaddr: ip4(&b[16..]),
        chaddr: [b[28], b[29], b[30], b[31], b[32], b[33]],
        server: None,
        prefix: None,
        router: None,
        dns: [[0; 4]; 3],
        n_dns: 0,
        lease_s: None,
        t1_s: None,
        t2_s: None,
    };
    let mut o = &b[240..];
    while let Some(&code) = o.first() {
        match code {
            255 => break,
            0 => o = &o[1..],
            _ => {
                let len = usize::from(*o.get(1)?);
                let v = o.get(2..2 + len)?;
                match (code, len) {
                    (53, 1) => m.kind = v[0],
                    (54, 4) => m.server = Some(ip4(v)),
                    (1, 4) => m.prefix = Some(u32_of(v).leading_ones() as u8),
                    (3, l) if l >= 4 => m.router = Some(ip4(v)),
                    (6, l) if l >= 4 => {
                        for (k, a) in v.as_chunks::<4>().0.iter().take(3).enumerate() {
                            m.dns[k] = *a;
                            m.n_dns = k as u8 + 1;
                        }
                    }
                    (51, 4) => m.lease_s = Some(u32_of(v)),
                    (58, 4) => m.t1_s = Some(u32_of(v)),
                    (59, 4) => m.t2_s = Some(u32_of(v)),
                    _ => {}
                }
                o = &o[2 + len..];
            }
        }
    }
    (m.kind != 0).then_some(m)
}
