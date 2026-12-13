//! ARP, DHCP, DNS and ping against scripted peers: what the station sends is framed with the
//! crate's own writers and parsed back with `wire::classify`, as the firmware does
//! (`firmware/netrun/src/ip.rs`); the peers' messages are built here byte by byte.
use nettcp::{
    dhcp::{self, Client, Lease},
    dns::{self, Lookup, Step},
    wire::{self, Datagram, Kind},
};

const MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
const ROUTER_MAC: [u8; 6] = [2, 0, 0, 0, 0, 0xfe];
const ME: [u8; 4] = [192, 168, 1, 23];
const ROUTER: [u8; 4] = [192, 168, 1, 1];
const DNS2: [u8; 4] = [9, 9, 9, 9];

// ---------------------------------------------------------------------------------------------
// frames

/// A datagram framed as the firmware sends it, and its parse.
fn udp_frame(src: ([u8; 4], u16), dst: ([u8; 4], u16), payload: &[u8]) -> (Vec<u8>, Datagram) {
    let mut f = vec![0u8; 1600];
    let at = wire::ETH_HDR + wire::IP_HDR + wire::UDP_HDR;
    f[at..at + payload.len()].copy_from_slice(payload);
    let n = wire::write_udp(&mut f, (MAC, [0xff; 6]), src, dst, payload.len(), 9);
    f.truncate(n);
    match wire::classify(&f) {
        Kind::Udp(d) => (f, d),
        k => panic!("not a datagram: {k:?}"),
    }
}

#[test]
fn udp_round_trip_and_bad_checksum() {
    let (mut f, d) = udp_frame((ME, 5000), (ROUTER, 53), b"hello");
    assert_eq!(
        (d.src, d.dst, d.src_port, d.dst_port),
        (ME, ROUTER, 5000, 53)
    );
    assert_eq!(&f[d.start..d.end], b"hello");
    // a byte changed: not taken
    let last = f.len() - 1;
    f[last] ^= 1;
    assert_eq!(wire::classify(&f), Kind::Other);
    // no checksum (0): taken
    let c = wire::ETH_HDR + wire::IP_HDR + 6;
    f[c..c + 2].fill(0);
    assert!(matches!(wire::classify(&f), Kind::Udp(_)));
}

#[test]
fn arp_reply_answers_the_asker() {
    let mut req = [0u8; 64];
    let n = wire::write_arp_request(&mut req, ROUTER_MAC, ROUTER, ME);
    let Kind::Arp {
        op,
        sender_mac,
        sender_ip,
        target_ip,
    } = wire::classify(&req[..n])
    else {
        panic!("not ARP")
    };
    assert_eq!(
        (op, sender_mac, sender_ip, target_ip),
        (1, ROUTER_MAC, ROUTER, ME)
    );
    let mut rep = [0u8; 64];
    let n = wire::write_arp_reply(&mut rep, MAC, ME, sender_mac, sender_ip);
    assert_eq!(n, 42);
    assert_eq!(&rep[..6], &ROUTER_MAC, "unicast to the asker");
    assert_eq!(
        wire::classify(&rep[..n]),
        Kind::Arp {
            op: 2,
            sender_mac: MAC,
            sender_ip: ME,
            target_ip: ROUTER
        }
    );
    assert_eq!(&rep[wire::ETH_HDR + 18..wire::ETH_HDR + 24], &ROUTER_MAC);
}

#[test]
fn ping_is_answered_in_place() {
    // an echo request with an IP option (4 bytes of no-ops), id 7, sequence 1, 32 bytes of data
    let mut f = vec![0u8; wire::ETH_HDR + 24 + 8 + 32];
    wire::write_eth(&mut f, MAC, ROUTER_MAC, wire::ETHERTYPE_IPV4);
    let total = f.len() - wire::ETH_HDR;
    {
        let ip = &mut f[wire::ETH_HDR..];
        ip[0] = 0x46;
        ip[2..4].copy_from_slice(&(total as u16).to_be_bytes());
        ip[8] = 64;
        ip[9] = 1;
        ip[12..16].copy_from_slice(&ROUTER);
        ip[16..20].copy_from_slice(&ME);
        ip[20..24].fill(1);
        let c = wire::checksum(0, &ip[..24]);
        ip[10..12].copy_from_slice(&c.to_be_bytes());
        let icmp = &mut ip[24..total];
        icmp[0] = 8;
        icmp[4..8].copy_from_slice(&[0, 7, 0, 1]);
        for (i, b) in icmp[8..].iter_mut().enumerate() {
            *b = i as u8;
        }
        let c = wire::checksum(0, icmp);
        icmp[2..4].copy_from_slice(&c.to_be_bytes());
    }
    assert_eq!(
        wire::classify(&f),
        Kind::Ping {
            src: ROUTER,
            dst: ME
        }
    );
    let data: Vec<u8> = f[f.len() - 36..].to_vec();
    let n = wire::echo_reply(&mut f, MAC);
    assert_eq!(n, wire::ETH_HDR + 20 + 8 + 32, "the option is not repeated");
    let r = &f[..n];
    assert_eq!((&r[..6], &r[6..12]), (&ROUTER_MAC[..], &MAC[..]));
    let ip = &r[wire::ETH_HDR..];
    assert_eq!(wire::checksum(0, &ip[..20]), 0);
    assert_eq!((&ip[12..16], &ip[16..20], ip[9]), (&ME[..], &ROUTER[..], 1));
    let icmp = &ip[20..];
    assert_eq!(icmp[0], 0, "echo reply");
    assert_eq!(wire::checksum(0, icmp), 0);
    assert_eq!(&icmp[4..], &data[..], "id, sequence and data as asked");
    // the reply is no request
    assert_eq!(wire::classify(r), Kind::Other);
}

// ---------------------------------------------------------------------------------------------
// DHCP

/// What the client sent, as a server reads it.
struct Sent {
    kind: u8,
    xid: u32,
    ciaddr: [u8; 4],
    requested: Option<[u8; 4]>,
    server_id: Option<[u8; 4]>,
    dst: [u8; 4],
}

fn opts(b: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut v = Vec::new();
    let mut i = 240;
    while i < b.len() && b[i] != 255 {
        if b[i] == 0 {
            i += 1;
            continue;
        }
        let len = usize::from(b[i + 1]);
        v.push((b[i], b[i + 2..i + 2 + len].to_vec()));
        i += 2 + len;
    }
    v
}

/// A DHCP server and a clock around the client.
struct Dhcp {
    c: Client,
    now: u64,
    xid: u32,
}

impl Dhcp {
    fn new() -> Self {
        let mut c = Client::new(MAC, 77);
        c.restart(0);
        Self { c, now: 0, xid: 0 }
    }

    /// What the client sends now (sent through the firmware's framing and parsed back).
    fn sent(&mut self) -> Option<Sent> {
        let mut out = [0u8; dhcp::MAX_MSG];
        let tx = self.c.poll(self.now, &mut out)?;
        let src = self.c.lease().map_or([0; 4], |l| l.ip);
        let (f, d) = udp_frame(
            (src, dhcp::CLIENT_PORT),
            (tx.dst, dhcp::SERVER_PORT),
            &out[..tx.len],
        );
        assert_eq!((d.src_port, d.dst_port), (68, 67));
        let b = &f[d.start..d.end];
        assert!(b.len() >= 300, "padded for old relays");
        assert_eq!((b[0], b[1], b[2]), (1, 1, 6));
        assert_eq!(&b[28..34], &MAC);
        assert_eq!(&b[236..240], &[99, 130, 83, 99]);
        let o = opts(b);
        let get = |code: u8| o.iter().find(|(c, _)| *c == code).map(|(_, v)| v.clone());
        assert_eq!(get(61).unwrap(), [&[1u8][..], &MAC[..]].concat());
        let ip = |v: Vec<u8>| [v[0], v[1], v[2], v[3]];
        let s = Sent {
            kind: get(53).unwrap()[0],
            xid: u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
            ciaddr: [b[12], b[13], b[14], b[15]],
            requested: get(50).map(ip),
            server_id: get(54).map(ip),
            dst: tx.dst,
        };
        self.xid = s.xid;
        Some(s)
    }

    /// The server's answer of `kind` with `ip` and these options to the last xid.
    fn answer(&mut self, kind: u8, ip: [u8; 4], extra: &[(u8, Vec<u8>)]) -> bool {
        let mut b = vec![0u8; 240];
        b[0] = 2;
        b[1] = 1;
        b[2] = 6;
        b[4..8].copy_from_slice(&self.xid.to_be_bytes());
        b[16..20].copy_from_slice(&ip);
        b[28..34].copy_from_slice(&MAC);
        b[236..240].copy_from_slice(&[99, 130, 83, 99]);
        let mut o: Vec<(u8, Vec<u8>)> = vec![(53, vec![kind]), (54, ROUTER.to_vec())];
        o.extend_from_slice(extra);
        for (c, v) in o {
            b.push(c);
            b.push(v.len() as u8);
            b.extend_from_slice(&v);
        }
        b.push(255);
        // (through the firmware's framing: the server's port to ours)
        let (f, d) = udp_frame((ROUTER, 67), (ME, 68), &b);
        self.c.input(&f[d.start..d.end], self.now)
    }

    fn lease_opts(lease_s: u32) -> Vec<(u8, Vec<u8>)> {
        vec![
            (1, vec![255, 255, 255, 0]),
            (3, ROUTER.to_vec()),
            (6, [ROUTER, DNS2].concat()),
            (51, lease_s.to_be_bytes().to_vec()),
        ]
    }

    /// DISCOVER, OFFER, REQUEST, ACK with a lease of `lease_s` seconds.
    fn bind(&mut self, lease_s: u32) -> Lease {
        let d = self.sent().expect("a DISCOVER at once");
        assert_eq!((d.kind, d.dst, d.ciaddr), (1, [255; 4], [0; 4]));
        assert!(!self.answer(2, ME, &[]), "an offer is no lease");
        let r = self.sent().expect("a REQUEST at once");
        assert_eq!(r.kind, 3);
        assert_eq!(r.xid, d.xid, "the same transaction");
        assert_eq!((r.requested, r.server_id), (Some(ME), Some(ROUTER)));
        assert_eq!(r.dst, [255; 4]);
        assert!(self.answer(5, ME, &Self::lease_opts(lease_s)));
        self.c.lease().unwrap()
    }
}

#[test]
fn dhcp_lease_from_discover_to_ack() {
    let mut t = Dhcp::new();
    let l = t.bind(3600);
    assert_eq!(l.ip, ME);
    assert_eq!(l.prefix, 24);
    assert_eq!(l.gateway, Some(ROUTER));
    assert_eq!(l.dns(), &[ROUTER, DNS2]);
    assert_eq!((l.server, l.lease_s), (ROUTER, 3600));
    // bound: quiet until T1
    assert!(t.sent().is_none());
    assert_eq!(t.c.poll_at(), Some(1_800_000));
}

#[test]
fn dhcp_ignores_other_transactions_and_clients() {
    let mut t = Dhcp::new();
    t.sent().unwrap();
    let xid = t.xid;
    t.xid ^= 1;
    t.answer(2, ME, &[]);
    t.xid = xid;
    // still discovering: the next DISCOVER after a second, not a REQUEST
    t.now = 999;
    assert!(t.sent().is_none());
    t.now = 1000;
    assert_eq!(t.sent().unwrap().kind, 1);
    // not BOOTP at all
    assert!(!t.c.input(&[0u8; 300], t.now));
    assert!(!t.c.input(&[], t.now));
}

#[test]
fn dhcp_retries_back_off_and_a_lost_request_restarts_discovery() {
    let mut t = Dhcp::new();
    let first = t.sent().unwrap();
    let mut at = Vec::new();
    for ms in 1..12_000 {
        t.now = ms;
        if let Some(s) = t.sent() {
            assert_eq!(s.kind, 1);
            at.push(ms);
        }
    }
    assert_eq!(at, [1000, 3000, 7000, 11_000], "1, 2, 4, 4 s apart");
    // an offer, then the server goes quiet: four REQUESTs, then discovery with a new xid
    t.answer(2, ME, &[]);
    let mut kinds = Vec::new();
    let start = t.now;
    for ms in start..start + 20_000 {
        t.now = ms;
        if let Some(s) = t.sent() {
            kinds.push(s.kind);
            if s.kind == 1 {
                assert_ne!(s.xid, first.xid);
                break;
            }
        }
    }
    assert_eq!(kinds, [3, 3, 3, 3, 1]);
}

#[test]
fn dhcp_renews_at_t1_with_the_server_and_rebinds_at_t2() {
    let mut t = Dhcp::new();
    t.bind(100);
    // T1 at 50 s: a unicast REQUEST to the server, from our address, no requested-address
    t.now = 49_999;
    assert!(t.sent().is_none());
    t.now = 50_000;
    let r = t.sent().unwrap();
    assert_eq!(r.kind, 3);
    assert_eq!(
        (r.dst, r.ciaddr, r.requested, r.server_id),
        (ROUTER, ME, None, None)
    );
    // the ACK: a lease of 100 s from now, the same terms
    assert!(!t.answer(5, ME, &Dhcp::lease_opts(100)), "the same lease");
    assert_eq!(t.c.poll_at(), Some(100_000));
    // no answer this time: again after half the time left to T2 (at least 4 s) …
    t.now = 100_000;
    assert_eq!(t.sent().unwrap().dst, ROUTER);
    let mut sends = Vec::new();
    for ms in 100_001..200_000 {
        t.now = ms;
        if let Some(s) = t.sent() {
            sends.push((ms, s.dst, s.kind));
        }
        if t.c.lease().is_none() {
            break;
        }
    }
    // T2 at 50 + 87.5 = 137.5 s: broadcast from then on; the lease ends at 150 s
    let renew: Vec<u64> = sends
        .iter()
        .filter(|s| s.1 == ROUTER)
        .map(|s| s.0)
        .collect();
    let rebind: Vec<u64> = sends
        .iter()
        .filter(|s| s.1 == [255; 4] && s.2 == 3)
        .map(|s| s.0)
        .collect();
    assert_eq!(renew, [118_750, 128_125, 132_812, 136_812]);
    assert_eq!(rebind, [137_500, 143_750, 147_750]);
    // the lease is gone at its end, and discovery starts at once
    assert_eq!(sends.last(), Some(&(150_000, [255; 4], 1)));
    assert_eq!(t.c.lease(), None);
}

#[test]
fn dhcp_renew_now_is_t1_now() {
    let mut t = Dhcp::new();
    t.bind(3600);
    t.now = 5000;
    t.c.renew_now(t.now);
    let r = t.sent().unwrap();
    assert_eq!((r.kind, r.dst, r.ciaddr), (3, ROUTER, ME));
    assert!(!t.answer(5, ME, &Dhcp::lease_opts(3600)));
    assert_eq!(t.c.poll_at(), Some(5000 + 1_800_000));
    assert_eq!(t.c.renewals, 1);
}

#[test]
fn dhcp_rebinding_ack_from_any_server_keeps_the_address() {
    let mut t = Dhcp::new();
    t.bind(80);
    t.now = 70_000;
    let s = t.sent().unwrap();
    assert_eq!(s.dst, [255; 4], "past T2: rebinding");
    assert!(t.answer(5, ME, &Dhcp::lease_opts(600)), "new terms");
    assert_eq!(t.c.renewals, 1);
    assert_eq!(t.c.lease().unwrap().lease_s, 600);
    assert_eq!(t.c.poll_at(), Some(370_000));
}

#[test]
fn dhcp_nak_and_link_changes_start_over() {
    let mut t = Dhcp::new();
    t.bind(100);
    t.now = 50_000;
    t.sent().unwrap();
    assert!(t.answer(6, [0; 4], &[]), "a NAK takes the lease");
    assert_eq!(t.c.lease(), None);
    assert_eq!(t.c.poll_at(), Some(t.now), "discovery at once");
    t.bind(100);
    // the link goes down: nothing to send, no lease
    t.c.stop();
    assert_eq!((t.c.lease(), t.c.poll_at()), (None, None));
    t.now = 60_000;
    assert!(t.sent().is_none());
    // up again: discovery from scratch
    t.c.restart(t.now);
    t.bind(100);
}

#[test]
fn dhcp_server_times_t1_t2() {
    let mut t = Dhcp::new();
    t.sent().unwrap();
    t.answer(2, ME, &[]);
    t.sent().unwrap();
    let mut o = Dhcp::lease_opts(1000);
    o.push((58, 10u32.to_be_bytes().to_vec()));
    o.push((59, 20u32.to_be_bytes().to_vec()));
    assert!(t.answer(5, ME, &o));
    assert_eq!(t.c.poll_at(), Some(10_000));
    t.now = 10_000;
    assert_eq!(t.sent().unwrap().dst, ROUTER);
    t.now = 20_000;
    assert_eq!(t.sent().unwrap().dst, [255; 4]);
}

// ---------------------------------------------------------------------------------------------
// DNS

/// The question of a query, as a server reads it: (id, name labels).
fn question(q: &[u8]) -> (u16, String) {
    assert_eq!(&q[2..6], &[1, 0, 0, 1], "recursion desired, one question");
    let mut i = 12;
    let mut name = Vec::new();
    while q[i] != 0 {
        let l = usize::from(q[i]);
        name.push(String::from_utf8(q[i + 1..i + 1 + l].to_vec()).unwrap());
        i += 1 + l;
    }
    assert_eq!(&q[i + 1..i + 5], &[0, 1, 0, 1], "type A, class IN");
    assert_eq!(q.len(), i + 5);
    (u16::from_be_bytes([q[0], q[1]]), name.join("."))
}

/// A server's answer to `q`: rcode, then answers as (type, data), names compressed to the
/// question's.
fn response(q: &[u8], rcode: u8, answers: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut b = q.to_vec();
    b[2] = 0x81;
    b[3] = 0x80 | rcode;
    b[6..8].copy_from_slice(&(answers.len() as u16).to_be_bytes());
    for (ty, data) in answers {
        b.extend_from_slice(&[0xc0, 12]);
        b.extend_from_slice(&ty.to_be_bytes());
        b.extend_from_slice(&[0, 1, 0, 0, 0, 60]);
        b.extend_from_slice(&(data.len() as u16).to_be_bytes());
        b.extend_from_slice(data);
    }
    b
}

/// The query of a step, sent through the firmware's framing and parsed back.
fn query_of(step: Step, out: &[u8]) -> ([u8; 4], Vec<u8>) {
    let Step::Send { server, len } = step else {
        panic!("no send: {step:?}")
    };
    let (f, d) = udp_frame((ME, 50_000), (server, dns::PORT), &out[..len]);
    (server, f[d.start..d.end].to_vec())
}

#[test]
fn dns_lookup_with_a_cname_on_the_way() {
    let mut l = Lookup::new("api.x.ai", 0x1234, &[ROUTER, DNS2]).unwrap();
    let mut out = [0u8; dns::MAX_QUERY];
    let (server, q) = query_of(l.poll(0, &mut out), &out);
    assert_eq!(server, ROUTER);
    assert_eq!(question(&q), (0x1234, "api.x.ai".into()));
    assert_eq!(l.poll(10, &mut out), Step::Wait(1000));
    // a CNAME (its target in plain labels), then the address
    let cname = b"\x04edge\x02cf\x03net\x00".to_vec();
    let r = response(&q, 0, &[(5, cname), (1, vec![104, 18, 2, 3])]);
    assert_eq!(l.input(&r), Some(Ok([104, 18, 2, 3])));
}

#[test]
fn dns_ignores_what_is_not_the_answer() {
    let mut l = Lookup::new("example.com.", 7, &[ROUTER]).unwrap();
    let mut out = [0u8; dns::MAX_QUERY];
    let (_, q) = query_of(l.poll(0, &mut out), &out);
    assert_eq!(
        question(&q).1,
        "example.com",
        "the root's dot is not a label"
    );
    let ok = response(&q, 0, &[(1, vec![1, 2, 3, 4])]);
    let mut other = ok.clone();
    other[1] ^= 1;
    assert_eq!(l.input(&other), None, "another id");
    assert_eq!(l.input(&q), None, "a query, not a response");
    assert_eq!(l.input(&ok[..ok.len() - 2]), None, "cut short");
    assert_eq!(l.input(&response(&q, 2, &[])), None, "a server failure");
    assert_eq!(l.input(&ok), Some(Ok([1, 2, 3, 4])));
}

#[test]
fn dns_no_such_name_and_no_address() {
    let mut l = Lookup::new("nope.example", 9, &[ROUTER]).unwrap();
    let mut out = [0u8; dns::MAX_QUERY];
    let (_, q) = query_of(l.poll(0, &mut out), &out);
    assert_eq!(
        l.input(&response(&q, 3, &[])),
        Some(Err(dns::Error::NotFound))
    );
    // only an AAAA record
    let r = response(&q, 0, &[(28, vec![0; 16])]);
    assert_eq!(l.input(&r), Some(Err(dns::Error::NotFound)));
}

#[test]
fn dns_retries_go_round_the_servers_then_give_up() {
    let mut l = Lookup::new("api.x.ai", 1, &[ROUTER, DNS2]).unwrap();
    let mut out = [0u8; dns::MAX_QUERY];
    let mut sends = Vec::new();
    let mut now = 0;
    loop {
        match l.poll(now, &mut out) {
            Step::Send { server, .. } => sends.push((now, server)),
            Step::Wait(at) => now = at,
            Step::Fail(e) => {
                assert_eq!(e, dns::Error::TimedOut);
                break;
            }
        }
    }
    assert_eq!(
        sends,
        [(0, ROUTER), (1000, DNS2), (3000, ROUTER), (6000, DNS2)]
    );
    assert_eq!(now, 10_000);
}

#[test]
fn dns_names_that_cannot_be_asked() {
    for name in ["", ".", "a..b", &"x".repeat(64), &"a.".repeat(130)] {
        assert_eq!(
            Lookup::new(name, 1, &[ROUTER]).err(),
            Some(dns::Error::BadName),
            "{name}"
        );
    }
    assert_eq!(Lookup::new("a.b", 1, &[]).err(), Some(dns::Error::NoServer));
}
