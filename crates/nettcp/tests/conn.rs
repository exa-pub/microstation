//! The state machine against a scripted peer: every segment the connection sends is parsed
//! back with `wire::classify`, every segment of the peer is built with `wire::Header`.
use nettcp::{
    wire::{self, Header, Kind, Segment, ACK, FIN, PSH, RST, SYN},
    Armed, Config, Conn, Error, Frame, IoError, State,
};

const ME: [u8; 4] = [192, 168, 1, 10];
const PEER: [u8; 4] = [104, 16, 1, 1];
const MY_PORT: u16 = 50_000;
const PEER_PORT: u16 = 443;
const ISS: u32 = 1000;
const IRS: u32 = 5_000_000;

/// A frame; `.1`: a copy made for the store (not one of the radio's).
#[derive(Debug)]
struct TestFrame(Vec<u8>, bool);

impl Frame for TestFrame {
    fn bytes(&self) -> &[u8] {
        &self.0
    }
    fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
    fn is_copy(&self) -> bool {
        self.1
    }
}

fn cfg() -> Config {
    Config {
        window: 128 * 1024,
        park_hard: 6,
        ..Config::default()
    }
}

/// A segment from the peer, as a frame with its parse.
fn peer_seg(
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    payload: &[u8],
    opts: Option<(u16, u8)>,
) -> (Segment, TestFrame) {
    let h = Header {
        src: PEER,
        dst: ME,
        src_port: PEER_PORT,
        dst_port: MY_PORT,
        seq,
        ack,
        flags,
        window,
        syn_opts: opts,
        sack: [(0, 0); 3],
        n_sack: 0,
    };
    let mut f = vec![0u8; wire::ETH_HDR + h.len() + payload.len()];
    wire::write_eth(&mut f, [2; 6], [4; 6], wire::ETHERTYPE_IPV4);
    let hl = h.len();
    f[wire::ETH_HDR + hl..].copy_from_slice(payload);
    h.write(&mut f[wire::ETH_HDR..], payload.len(), 7);
    match wire::classify(&f) {
        Kind::Tcp(s) => (s, TestFrame(f, false)),
        k => panic!("not a segment: {k:?}"),
    }
}

/// What the connection sent: parsed, with its payload.
#[derive(Debug)]
struct Out {
    seg: Segment,
    data: Vec<u8>,
}

struct T {
    c: Conn<TestFrame>,
    now: u64,
    freed: usize,
    /// peer's next sequence number
    pseq: u32,
}

impl T {
    fn new(cfg: Config, sbuf: usize) -> Self {
        let c = Conn::connect(
            cfg,
            (ME, MY_PORT),
            (PEER, PEER_PORT),
            ISS,
            vec![0; sbuf].into_boxed_slice(),
            0,
        );
        Self {
            c,
            now: 0,
            freed: 0,
            pseq: IRS + 1,
        }
    }

    fn out(&mut self) -> Vec<Out> {
        let mut v = Vec::new();
        loop {
            let mut buf = vec![0u8; 1600];
            let Some(n) = self.c.poll_output(self.now, &mut buf[wire::ETH_HDR..], 1) else {
                break;
            };
            wire::write_eth(&mut buf, [4; 6], [2; 6], wire::ETHERTYPE_IPV4);
            buf.truncate(wire::ETH_HDR + n);
            match wire::classify(&buf) {
                Kind::Tcp(seg) => {
                    assert_eq!(
                        (seg.src, seg.dst, seg.src_port, seg.dst_port),
                        (ME, PEER, MY_PORT, PEER_PORT)
                    );
                    v.push(Out {
                        data: buf[seg.start..seg.end].to_vec(),
                        seg,
                    });
                }
                k => panic!("sent something odd: {k:?}"),
            }
            assert!(v.len() < 1000);
        }
        v
    }

    fn input(&mut self, s: (Segment, TestFrame)) -> nettcp::Wake {
        let mut freed = 0;
        let w = self
            .c
            .input(&s.0, s.1, self.now, &mut |f| freed += usize::from(!f.1));
        self.freed += freed;
        w
    }

    /// As the firmware's driver does: a copy of the payload when the connection wants one
    /// (the radio's frame is freed at once).
    fn input_copying(&mut self, s: (Segment, TestFrame)) -> nettcp::Wake {
        if !self.c.wants_copy(&s.0) {
            return self.input(s);
        }
        let (mut seg, f) = s;
        let copy = TestFrame(f.0[seg.start..seg.end].to_vec(), true);
        self.freed += 1;
        seg.end -= seg.start;
        seg.start = 0;
        self.input((seg, copy))
    }

    /// SYN out, SYN-ACK in (window scale `ws` offered by the peer, or none), ACK out.
    fn establish(&mut self, ws: Option<u8>) -> Vec<Out> {
        let o = self.out();
        assert_eq!(o.len(), 1);
        let syn = &o[0].seg;
        assert_eq!(syn.flags, SYN);
        assert_eq!(syn.seq, ISS);
        assert_eq!(syn.mss, Some(1460));
        assert_eq!(syn.wscale, Some(2));
        assert_eq!(syn.window, 0xffff);
        self.now += 20;
        let mut sa = peer_seg(
            IRS,
            ISS + 1,
            SYN | ACK,
            64_000,
            &[],
            Some((1400, ws.unwrap_or(0))),
        );
        assert!(sa.0.sack_ok);
        if ws.is_none() {
            sa.0.wscale = None;
        }
        self.input(sa);
        assert_eq!(self.c.state(), State::Established);
        self.freed = 0;
        self.out()
    }

    /// Peer data in order.
    fn data(&mut self, payload: &[u8]) -> nettcp::Wake {
        let s = peer_seg(self.pseq, ISS + 1, ACK, 64_000, payload, None);
        self.pseq += payload.len() as u32;
        self.input(s)
    }

    fn read_all(&mut self) -> Vec<u8> {
        let mut v = vec![0u8; 1 << 20];
        let mut freed = 0;
        let n = self
            .c
            .recv(&mut v, self.now, &mut |f| freed += usize::from(!f.1))
            .unwrap();
        self.freed += freed;
        v.truncate(n);
        v
    }
}

fn payload(n: usize, tag: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(7).wrapping_add(tag))
        .collect()
}

#[test]
fn handshake_offers_mss_and_scale_and_acks() {
    let mut t = T::new(cfg(), 4096);
    let o = t.establish(Some(7));
    assert_eq!(o.len(), 1);
    assert_eq!(o[0].seg.flags, ACK);
    assert_eq!(o[0].seg.ack, IRS + 1);
    // 128 kB >> 2
    assert_eq!(o[0].seg.window, 32768);
}

#[test]
fn no_scale_from_peer_caps_the_window() {
    let mut t = T::new(cfg(), 4096);
    let o = t.establish(None);
    assert_eq!(o[0].seg.window, 0xffff);
}

#[test]
fn syn_is_sent_again_after_its_timeout_and_rtt_backs_off() {
    let mut t = T::new(cfg(), 4096);
    assert_eq!(t.out().len(), 1);
    assert_eq!(t.c.poll_at(), Some(1000));
    t.now = 999;
    assert!(t.out().is_empty());
    t.now = 1000;
    let o = t.out();
    assert_eq!(o.len(), 1);
    assert_eq!(o[0].seg.flags, SYN);
    assert_eq!(t.c.poll_at(), Some(3000));
}

#[test]
fn refused() {
    let mut t = T::new(cfg(), 4096);
    t.out();
    t.input(peer_seg(0, ISS + 1, RST | ACK, 0, &[], None));
    assert_eq!(t.c.state(), State::Closed);
    assert_eq!(t.c.error(), Some(Error::Refused));
    assert!(t.out().is_empty(), "no reset for a reset");
}

#[test]
fn in_order_data_is_parked_and_read_from_the_frame() {
    let mut t = T::new(cfg(), 4096);
    t.establish(Some(7));
    let a = payload(1400, 1);
    let w = t.data(&a);
    assert!(w.readable);
    // one segment: the ACK waits (delayed)
    assert!(t.out().is_empty());
    assert_eq!(t.c.poll_at(), Some(t.now + 10));
    // the second one: ACK at once
    let b = payload(1400, 2);
    t.data(&b);
    let o = t.out();
    assert_eq!(o.len(), 1);
    assert_eq!(o[0].seg.ack, IRS + 1 + 2800);
    // window: what was taken plus 128 kB, minus nothing read yet
    assert_eq!(u32::from(o[0].seg.window) << 2, 128 * 1024 - 2800);
    assert_eq!(t.c.parked(), 2);
    assert_eq!(t.freed, 0, "parked frames are kept");
    // read through the copy path
    let got = t.read_all();
    assert_eq!(got, [a, b].concat());
    assert_eq!(t.freed, 2);
}

#[test]
fn zero_copy_hands_out_the_frame_and_counts_it_read() {
    let mut t = T::new(cfg(), 4096);
    t.establish(Some(7));
    let a = payload(1000, 3);
    t.data(&a);
    let mut s = t.c.recv_seg(t.now, &mut |_f| {}).unwrap().unwrap();
    assert_eq!(s.data(), &a[..]);
    s.data_mut()[0] ^= 0xff; // changed in place
    assert_eq!(s.data()[0], a[0] ^ 0xff);
    assert!(matches!(
        t.c.recv_seg(t.now, &mut |_f| {}),
        Err(IoError::WouldBlock)
    ));
    // the next ACK announces the whole window again
    t.now += 10;
    let o = t.out();
    assert_eq!(u32::from(o[0].seg.window) << 2, 128 * 1024);
}

#[test]
fn out_of_order_is_kept_and_reported_with_sack_until_the_gap_is_filled() {
    let mut t = T::new(cfg(), 4096);
    t.establish(Some(7));
    let (a, b, c) = (payload(1400, 4), payload(1400, 5), payload(1400, 6));
    let base = t.pseq;
    // b and c arrive, a is missing
    t.input(peer_seg(base + 1400, ISS + 1, ACK, 64_000, &b, None));
    let o = t.out();
    assert_eq!(o.len(), 1, "an immediate duplicate ACK");
    assert_eq!(o[0].seg.ack, base);
    assert_eq!(o[0].seg.sack1, Some((base + 1400, base + 2800)));
    t.input(peer_seg(base + 2800, ISS + 1, ACK, 64_000, &c, None));
    let o = t.out();
    assert_eq!(o[0].seg.sack1, Some((base + 1400, base + 4200)), "merged");
    assert_eq!(t.freed, 0, "kept");
    assert_eq!(t.c.stats.ooo_kept, 2);
    // the gap is filled: everything is in order, acknowledged at once
    t.input(peer_seg(base, ISS + 1, ACK, 64_000, &a, None));
    let o = t.out();
    assert_eq!(o[0].seg.ack, base + 4200);
    assert_eq!(o[0].seg.sack1, None);
    assert_eq!(t.read_all(), [a, b, c].concat());
}

#[test]
fn out_of_order_beyond_the_park_limit_is_dropped() {
    // park and store together hold at most `park_hard` (6 here) frames
    let mut t = T::new(cfg(), 4096);
    t.establish(Some(7));
    let base = t.pseq;
    for i in 1..=8u32 {
        t.input(peer_seg(
            base + i * 100,
            ISS + 1,
            ACK,
            64_000,
            &payload(100, i as u8),
            None,
        ));
    }
    assert_eq!(t.c.stats.ooo_kept, 6);
    assert_eq!(t.c.stats.ooo_dropped, 2);
    assert_eq!(t.freed, 2);
    // the gap is filled: the segment furthest ahead makes room for it, the rest follows
    t.input(peer_seg(base, ISS + 1, ACK, 64_000, &payload(100, 0), None));
    assert_eq!(t.c.stats.ooo_dropped, 3);
    assert_eq!(t.c.parked(), 6);
    assert_eq!(t.read_all().len(), 600);
    let o = t.out();
    assert_eq!(o.last().unwrap().seg.ack, base + 600);
}

#[test]
fn old_data_is_acked_again_and_counted() {
    let mut t = T::new(cfg(), 4096);
    t.establish(Some(7));
    let p = payload(500, 6);
    t.data(&p);
    t.now += 10;
    t.out();
    // the same segment again
    t.input(peer_seg(IRS + 1, ISS + 1, ACK, 64_000, &p, None));
    assert_eq!(t.c.stats.dup_in, 1);
    let o = t.out();
    assert_eq!(o.len(), 1);
    assert_eq!(o[0].seg.ack, IRS + 501);
    // partly old: the new part is kept
    let q = payload(1000, 7);
    t.input(peer_seg(
        IRS + 1,
        ISS + 1,
        ACK,
        64_000,
        &[&p[..], &q[..500]].concat(),
        None,
    ));
    assert_eq!(t.read_all(), [&p[..], &q[..500]].concat());
}

#[test]
fn a_full_park_drops() {
    let mut t = T::new(cfg(), 4096);
    t.establish(Some(7));
    for i in 0..6 {
        t.data(&payload(1400, i));
    }
    assert_eq!(t.c.parked(), 6);
    // the seventh: dropped, not acknowledged
    t.out();
    let before = t.freed;
    let s = peer_seg(t.pseq, ISS + 1, ACK, 64_000, &payload(1400, 6), None);
    t.input(s);
    assert_eq!(t.freed, before + 1);
    assert_eq!(t.c.stats.overflow_dropped, 1);
    t.now += 50;
    assert!(t.out().is_empty(), "nothing new to acknowledge");
    // the reader takes one: a window update goes out at once (something was dropped)
    let mut buf = [0u8; 1400];
    t.c.recv(&mut buf, t.now, &mut |_f| {}).unwrap();
    let o = t.out();
    assert_eq!(o.len(), 1);
    assert_eq!(o[0].seg.ack, IRS + 1 + 6 * 1400);
    // the sender's retransmission of the dropped one is taken
    t.input(peer_seg(
        IRS + 1 + 6 * 1400,
        ISS + 1,
        ACK,
        64_000,
        &payload(1400, 6),
        None,
    ));
    assert_eq!(t.c.parked(), 6);
}

#[test]
fn sending_segments_by_mss_and_acks_free_the_buffer() {
    let mut t = T::new(cfg(), 16_384);
    t.establish(Some(7));
    let msg = payload(5000, 9);
    assert_eq!(t.c.send(&msg, t.now).unwrap(), 5000);
    let o = t.out();
    assert_eq!(o.len(), 4, "1400 × 3 + 800 (peer MSS 1400)");
    let sent: Vec<u8> = o.iter().flat_map(|x| x.data.clone()).collect();
    assert_eq!(sent, msg);
    assert_eq!(o[0].seg.seq, ISS + 1);
    assert!(o[3].seg.has(PSH));
    assert!(!o[0].seg.has(PSH));
    assert_eq!(t.c.send_room(), 16_384 - 5000);
    t.now += 30;
    t.input(peer_seg(t.pseq, ISS + 1 + 5000, ACK, 64_000, &[], None));
    assert!(t.c.all_acked());
    assert_eq!(t.c.send_room(), 16_384);
    assert_eq!(t.c.poll_at(), None);
}

/// Every segment written into an `out` of 40 B + the MSS (the IP MTU of 1500 B; the firmware's
/// 1536 B frame less the Ethernet header is more): the SACK blocks — 0 to 3, options of 0, 12,
/// 20 or 28 B — come out of the data, for new data, an RTO's retransmission, a fast
/// retransmission and the window probe. (Data of a full MSS with three blocks was 1528 B and
/// overran the buffer.)
#[test]
fn sack_blocks_come_out_of_the_data_within_the_mtu() {
    const MTU: usize = 1500;
    // all of `out`, as the firmware sends it: (segment, payload)
    fn drain(t: &mut T) -> Vec<(Segment, Vec<u8>)> {
        let mut v = Vec::new();
        loop {
            let mut buf = vec![0u8; wire::ETH_HDR + MTU];
            let Some(n) = t.c.poll_output(t.now, &mut buf[wire::ETH_HDR..], 1) else {
                break;
            };
            assert!(n <= MTU, "{n} B");
            wire::write_eth(&mut buf, [4; 6], [2; 6], wire::ETHERTYPE_IPV4);
            buf.truncate(wire::ETH_HDR + n);
            let Kind::Tcp(seg) = wire::classify(&buf) else {
                panic!("not a segment");
            };
            v.push((seg, buf[seg.start..seg.end].to_vec()));
            assert!(v.len() < 1000);
        }
        v
    }
    for blocks in 0..=3u32 {
        let mut t = T::new(cfg(), 65_536);
        t.out();
        t.now += 20;
        t.input(peer_seg(
            IRS,
            ISS + 1,
            SYN | ACK,
            64_000,
            &[],
            Some((1460, 7)),
        ));
        t.out();
        // `blocks` segments of the peer ahead of gaps: as many SACK blocks
        for i in 0..blocks {
            t.input(peer_seg(
                t.pseq + 200 * i + 100,
                ISS + 1,
                ACK,
                64_000,
                &payload(100, 1),
                None,
            ));
        }
        t.out();
        let opts = if blocks == 0 {
            0
        } else {
            4 + 8 * blocks as usize
        };
        let msg = payload(30_000, 3);
        t.c.send(&msg, t.now).unwrap();
        let sent = drain(&mut t);
        assert!(sent.len() >= 2);
        for (seg, data) in &sent {
            assert_eq!(seg.start - wire::ETH_HDR - 40, opts, "{blocks} blocks");
            assert!(data.len() + opts <= 1460, "{} + {opts}", data.len());
        }
        assert_eq!(sent[0].1.len() + opts, 1460, "full segments");
        let all: Vec<u8> = sent.iter().flat_map(|s| s.1.clone()).collect();
        assert_eq!(all, msg[..all.len()]);
        // duplicate ACKs (the first may be a window update: four): the first segment again
        for _ in 0..4 {
            t.input(peer_seg(t.pseq, ISS + 1, ACK, 64_000, &[], None));
        }
        let fast = drain(&mut t);
        assert_eq!(fast[0].0.seq, ISS + 1);
        assert_eq!(fast[0].1.len() + opts, 1460);
        // the RTO: sent again from the start, within the MTU
        t.now = t.c.poll_at().unwrap();
        let rto = drain(&mut t);
        assert_eq!(rto[0].0.seq, ISS + 1);
        assert_eq!(rto[0].1, msg[..1460 - opts]);
        // all acknowledged, the window closed (the peer's sequence number after what it sent
        // ahead of its gaps): a one-byte probe
        let acked = ISS + 1 + all.len() as u32;
        t.input(peer_seg(t.pseq + 200 * blocks, acked, ACK, 0, &[], None));
        drain(&mut t);
        t.now = t.c.poll_at().unwrap();
        let probe = drain(&mut t);
        assert_eq!(probe[0].1.len(), 1);
    }
}

#[test]
fn a_lost_segment_is_sent_again_after_the_rto_with_backoff() {
    let mut t = T::new(cfg(), 16_384);
    t.establish(Some(7));
    t.c.send(&payload(1000, 1), t.now).unwrap();
    let o = t.out();
    assert_eq!(o.len(), 1);
    // RTT from the handshake: 20 ms → RTO = max(200, 20 + 40)
    let first = t.now;
    assert_eq!(t.c.poll_at(), Some(first + 200));
    t.now = first + 200;
    let o = t.out();
    assert_eq!(o.len(), 1);
    assert_eq!(o[0].seg.seq, ISS + 1);
    assert_eq!(t.c.stats.rtos, 1);
    assert_eq!(t.c.poll_at(), Some(first + 200 + 400));
    // the ACK of the retransmission: no RTT sample from it (Karn), the timer stops
    t.now += 50;
    t.input(peer_seg(t.pseq, ISS + 1001, ACK, 64_000, &[], None));
    assert_eq!(t.c.poll_at(), None);
}

#[test]
fn three_duplicate_acks_retransmit_and_partial_acks_continue() {
    let mut t = T::new(cfg(), 65_536);
    t.establish(Some(0));
    t.c.send(&payload(1400 * 8, 2), t.now).unwrap();
    let o = t.out();
    assert_eq!(o.len(), 8, "initial window 10 segments");
    // segments 0 and 2 are lost: the peer acks the start three more times
    let dup = |t: &mut T| t.input(peer_seg(t.pseq, ISS + 1, ACK, 64_000, &[], None));
    t.now += 20;
    dup(&mut t);
    dup(&mut t);
    assert!(t.out().is_empty());
    dup(&mut t);
    let o = t.out();
    assert_eq!(o[0].seg.seq, ISS + 1, "fast retransmit of the first hole");
    assert_eq!(t.c.stats.fast_retransmits, 1);
    // partial ACK up to the second hole: it goes out at once
    t.now += 20;
    t.input(peer_seg(t.pseq, ISS + 1 + 2 * 1400, ACK, 64_000, &[], None));
    let o = t.out();
    assert_eq!(o[0].seg.seq, ISS + 1 + 2 * 1400);
    // full ACK ends the recovery
    t.input(peer_seg(t.pseq, ISS + 1 + 8 * 1400, ACK, 64_000, &[], None));
    assert!(t.c.all_acked());
}

#[test]
fn zero_window_is_probed() {
    let mut t = T::new(cfg(), 16_384);
    t.establish(Some(0));
    // the peer closes its window
    t.input(peer_seg(t.pseq, ISS + 1, ACK, 0, &[], None));
    t.c.send(&payload(100, 1), t.now).unwrap();
    assert!(t.out().is_empty());
    let at = t.c.poll_at().expect("persist timer");
    t.now = at;
    let o = t.out();
    assert_eq!(o.len(), 1);
    assert_eq!(o[0].data.len(), 1, "a one-byte probe");
    // the window opens: the rest follows
    t.input(peer_seg(t.pseq, ISS + 2, ACK, 64_000, &[], None));
    let o = t.out();
    assert_eq!(o[0].data.len(), 99);
}

#[test]
fn peer_closes_first() {
    let mut t = T::new(cfg(), 4096);
    t.establish(Some(7));
    t.data(&payload(10, 1));
    let s = peer_seg(t.pseq, ISS + 1, ACK | FIN, 64_000, &[], None);
    t.input(s);
    assert_eq!(t.c.state(), State::CloseWait);
    let o = t.out();
    assert_eq!(o[0].seg.ack, t.pseq + 1);
    assert_eq!(t.read_all().len(), 10);
    assert_eq!(t.c.recv(&mut [0; 10], t.now, &mut |_f| {}), Ok(0));
    t.c.close();
    assert_eq!(t.c.state(), State::LastAck);
    let o = t.out();
    assert_eq!(o.len(), 1);
    assert!(o[0].seg.has(FIN));
    t.input(peer_seg(t.pseq + 1, ISS + 2, ACK, 64_000, &[], None));
    assert_eq!(t.c.state(), State::Closed);
    assert!(t.c.finished());
    assert_eq!(t.c.error(), None);
}

#[test]
fn we_close_first_after_the_data() {
    let mut t = T::new(cfg(), 4096);
    t.establish(Some(7));
    t.c.send(&payload(300, 1), t.now).unwrap();
    t.c.close();
    assert!(matches!(t.c.send(b"x", t.now), Err(IoError::Closed)));
    let o = t.out();
    assert_eq!(o.len(), 2);
    assert!(o[1].seg.has(FIN));
    assert_eq!(o[1].seg.seq, ISS + 301);
    t.input(peer_seg(t.pseq, ISS + 302, ACK, 64_000, &[], None));
    assert_eq!(t.c.state(), State::FinWait2);
    assert!(t.c.all_acked());
    // the peer's last data and FIN are still read
    t.data(&payload(50, 2));
    t.input(peer_seg(t.pseq, ISS + 302, ACK | FIN, 64_000, &[], None));
    assert_eq!(t.c.state(), State::TimeWait);
    assert_eq!(t.out().len(), 1);
    assert_eq!(t.read_all().len(), 50);
    t.now += 2000;
    t.out();
    assert!(t.c.finished());
}

#[test]
fn a_reset_ends_the_connection_and_frees_what_is_parked() {
    let mut t = T::new(cfg(), 4096);
    t.establish(Some(7));
    t.data(&payload(100, 1));
    t.data(&payload(100, 2));
    let s = peer_seg(t.pseq, 0, RST, 0, &[], None);
    t.input(s);
    assert_eq!(t.c.error(), Some(Error::Reset));
    assert_eq!(t.freed, 3);
    assert!(matches!(
        t.c.recv(&mut [0; 10], t.now, &mut |_f| {}),
        Err(IoError::Failed(Error::Reset))
    ));
    // a reset outside the window is ignored
    let mut t = T::new(cfg(), 4096);
    t.establish(Some(7));
    t.input(peer_seg(t.pseq + 10_000_000, 0, RST, 0, &[], None));
    assert_eq!(t.c.state(), State::Established);
}

#[test]
fn abort_sends_a_reset() {
    let mut t = T::new(cfg(), 4096);
    t.establish(Some(7));
    t.c.abort(&mut |_f| {});
    let o = t.out();
    assert_eq!(o.len(), 1);
    assert!(o[0].seg.has(RST));
    assert!(t.c.finished());
}

#[test]
fn silence_with_data_outstanding_times_out() {
    let mut t = T::new(cfg(), 4096);
    t.establish(Some(7));
    t.c.send(&payload(100, 1), t.now).unwrap();
    t.out();
    let mut last = t.now;
    while t.c.state() != State::Closed {
        t.now = t.c.poll_at().unwrap();
        assert!(t.now - last < 61_000);
        last = t.now;
        t.out();
    }
    assert_eq!(t.c.error(), Some(Error::TimedOut));
    assert!(t.now >= 60_000);
}

/// What we sent never arrives (an 815 B request, as the sign-in's poll), while the peer keeps
/// talking — data every second that acknowledges nothing new. The RTO backs off to its cap and
/// the user timeout fires 60 s after the request went out: the peer's other segments do not
/// keep a dead upload open (they did: every segment restarted the timeout).
#[test]
fn a_peer_that_talks_but_never_acks_what_we_sent_times_out() {
    let mut t = T::new(cfg(), 4096);
    t.establish(Some(7));
    t.c.send(&payload(815, 1), t.now).unwrap();
    let sent = t.now;
    assert_eq!(t.out()[0].data.len(), 815);
    let mut next_talk = t.now + 1000;
    let mut resent = 0;
    while t.c.state() != State::Closed {
        assert!(t.now < sent + 300_000, "still open after 5 minutes");
        let at = t.c.poll_at().unwrap().min(next_talk);
        t.now = at;
        if t.now == next_talk {
            next_talk += 1000;
            t.data(&payload(100, 2));
        }
        resent += t.out().iter().filter(|o| o.data.len() == 815).count();
    }
    assert_eq!(t.c.error(), Some(Error::TimedOut));
    assert!(
        t.now >= sent + 60_000 && t.now < sent + 61_000,
        "{}",
        t.now - sent
    );
    assert!(resent >= 5, "sent again with backoff: {resent}");
}

/// A peer that keeps its window closed and answers the probes keeps the connection past the
/// user timeout: waiting for its window is not a lack of progress (RFC 1122 4.2.2.17). (The
/// probes back off with the RTO; once one is more than the user timeout after the last answer,
/// the connection ends — after 111 s here.)
#[test]
fn a_closed_window_answered_does_not_time_out() {
    let mut t = T::new(cfg(), 4096);
    t.establish(Some(0));
    t.input(peer_seg(t.pseq, ISS + 1, ACK, 0, &[], None));
    t.c.send(&payload(500, 1), t.now).unwrap();
    assert!(t.out().is_empty());
    let start = t.now;
    while t.now < start + 100_000 {
        t.now = t.c.poll_at().unwrap();
        for o in t.out() {
            // the probe's byte is not taken; the window stays closed
            assert!(o.data.len() <= 1);
            t.input(peer_seg(t.pseq, ISS + 1, ACK, 0, &[], None));
        }
        assert_eq!(t.c.state(), State::Established);
    }
    t.input(peer_seg(t.pseq, ISS + 1, ACK, 64_000, &[], None));
    // (the rest after the probe's byte, which is sent again when its timer runs out)
    let o = t.out();
    let end = o
        .iter()
        .map(|o| o.seg.seq + o.data.len() as u32)
        .max()
        .unwrap();
    assert_eq!(end, ISS + 1 + 500);
}

/// The firmware's timer task against a fake clock: it sleeps until the connections' earliest
/// deadline, at most 1 s, armed in [`Armed`]; after every change the changer flushes what is
/// due and wakes it if a deadline moved earlier (`netrun::tcp::flush`). A lone segment on an
/// idle connection (its ACK delayed 10 ms) and data written on it (its RTO) are served at
/// their time, not at the end of the second the task had gone to sleep for.
#[test]
fn the_timer_task_wakes_for_an_earlier_deadline() {
    // the task: arm (as `timers` does, with the connections read in the same step)
    fn arm(t: &T, armed: &mut Armed) -> u64 {
        let at = t.c.poll_at().map_or(t.now + 1000, |a| a.min(t.now + 1000));
        armed.arm(at);
        at
    }
    let mut t = T::new(cfg(), 4096);
    t.establish(Some(7));
    let mut armed = Armed::new();
    let mut sleep_until = arm(&t, &mut armed);
    assert_eq!(sleep_until, t.now + 1000, "idle: nothing due");
    // a segment arrives at +5 ms; the receive path flushes (nothing due yet) and asks
    t.now += 5;
    t.data(&payload(100, 1));
    assert!(t.out().is_empty(), "the ACK is delayed");
    assert!(
        armed.wake_for(t.c.poll_at()),
        "an earlier deadline wakes the task"
    );
    armed.disarm();
    sleep_until = arm(&t, &mut armed);
    assert_eq!(sleep_until, t.now + 10);
    t.now = sleep_until;
    let o = t.out();
    assert_eq!(o.len(), 1, "the ACK at its time, 10 ms after the segment");
    assert_eq!(o[0].seg.ack, t.pseq);
    // armed again: nothing due; data written goes out at once and arms its RTO
    sleep_until = arm(&t, &mut armed);
    assert_eq!(sleep_until, t.now + 1000);
    t.now += 3;
    t.c.send(&payload(500, 2), t.now).unwrap();
    assert_eq!(t.out().len(), 1);
    let rto = t.c.poll_at().unwrap();
    assert!(rto < sleep_until);
    assert!(armed.wake_for(Some(rto)));
    armed.disarm();
    assert_eq!(arm(&t, &mut armed), rto);
    // a later deadline does not wake it
    assert!(!armed.wake_for(Some(rto + 1)));
    assert!(!armed.wake_for(None));
    // nor does anything while it is awake (it reads the connections before it sleeps)
    armed.disarm();
    assert!(!armed.wake_for(Some(0)));
}

#[test]
fn an_idle_connection_does_not_time_out() {
    let mut t = T::new(cfg(), 4096);
    t.establish(Some(7));
    assert_eq!(t.c.poll_at(), None);
    t.now += 3_600_000;
    assert!(t.out().is_empty());
    assert_eq!(t.c.state(), State::Established);
}

#[test]
fn many_segments_through_a_lossy_peer() {
    // a peer that drops every 7th segment the station sends: the data arrives whole
    let mut t = T::new(cfg(), 8192);
    t.establish(Some(7));
    let msg = payload(200_000, 3);
    let mut written = 0;
    let mut got: Vec<u8> = Vec::new();
    let mut n = 0u32;
    let mut rounds = 0;
    while got.len() < msg.len() {
        rounds += 1;
        assert!(rounds < 10_000);
        if written < msg.len() {
            if let Ok(k) = t.c.send(&msg[written..], t.now) {
                written += k;
            }
        }
        let o = t.out();
        let idle = o.is_empty();
        for s in o {
            n += 1;
            if n.is_multiple_of(7) || s.data.is_empty() {
                continue;
            }
            // the peer: in-order only (cumulative ACK of what it has)
            let have = ISS + 1 + got.len() as u32;
            if s.seg.seq == have {
                got.extend_from_slice(&s.data);
            }
            let ack = ISS + 1 + got.len() as u32;
            t.input(peer_seg(t.pseq, ack, ACK, 64_000, &[], None));
        }
        // (time runs on to the next timer only when there was nothing to send)
        t.now += 10;
        if idle {
            if let Some(at) = t.c.poll_at() {
                t.now = t.now.max(at);
            }
        }
    }
    assert_eq!(got, msg);
    assert_eq!(t.c.state(), State::Established);
    assert!(t.c.stats.fast_retransmits > 0);
}

#[test]
fn wire_checksums_detect_damage() {
    let (_, mut f) = peer_seg(1, 2, ACK, 100, b"hello", None);
    let n = f.0.len();
    f.0[n - 1] ^= 1;
    assert_eq!(wire::classify(&f.0), Kind::BadTcp);
}

#[test]
fn arp_requests_and_neighbors() {
    let mut f = [0u8; 64];
    let n = wire::write_arp_request(&mut f, [1, 2, 3, 4, 5, 6], ME, [192, 168, 1, 1]);
    match wire::classify(&f[..n]) {
        Kind::Arp {
            op,
            sender_mac,
            sender_ip,
            target_ip,
        } => {
            assert_eq!(
                (op, sender_mac, sender_ip, target_ip),
                (1, [1, 2, 3, 4, 5, 6], ME, [192, 168, 1, 1])
            );
        }
        k => panic!("{k:?}"),
    }
    let mut nb = nettcp::Neighbors::new();
    nb.learn([192, 168, 1, 1], [9; 6]);
    assert_eq!(nb.get([192, 168, 1, 1]), Some([9; 6]));
    nb.learn([192, 168, 1, 1], [8; 6]);
    assert_eq!(nb.get([192, 168, 1, 1]), Some([8; 6]));
    for i in 0..4 {
        nb.learn([10, 0, 0, i], [i; 6]);
    }
    assert_eq!(nb.get([192, 168, 1, 1]), None, "the oldest goes");
}

#[test]
fn checksum_by_words_matches_pairs_at_every_offset_and_length() {
    fn simple(init: u32, d: &[u8]) -> u16 {
        let mut sum = u64::from(init);
        for p in d.chunks(2) {
            sum += u64::from(p[0]) << 8 | u64::from(*p.get(1).unwrap_or(&0));
        }
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        !(sum as u16)
    }
    let mut x = 0x1234_5678u32;
    let buf: Vec<u8> = (0..1600)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect();
    for off in 0..8 {
        for len in (0..80).chain([1459, 1460, 1500, 1513, 1514]) {
            let d = &buf[off..off + len];
            assert_eq!(
                wire::checksum(77, d),
                simple(77, d),
                "offset {off} length {len}"
            );
        }
    }
}

/// A window that follows the reader's room: lowering it never moves the right edge back;
/// raising it again sends a window update at once.
#[test]
fn a_variable_window_never_shrinks_and_reopens_with_an_update() {
    let mut t = T::new(cfg(), 4096);
    let o = t.establish(Some(7));
    let edge0 = o[0].seg.ack + (u32::from(o[0].seg.window) << 2);
    // the reader's room is almost gone: 4 kB offered from now on, but the edge stays
    t.c.set_window(4096, t.now);
    let a = payload(1400, 1);
    let mut last = edge0;
    for _ in 0..120 {
        t.data(&a);
        let _ = t.read_all();
        t.now += 20;
        for o in t.out() {
            let edge = o.seg.ack + (u32::from(o.seg.window) << 2);
            assert!(
                edge.wrapping_sub(last) as i32 >= 0,
                "the edge never moves back"
            );
            last = edge;
            let taken = o.seg.ack - (IRS + 1);
            assert_eq!(edge, (IRS + 1 + taken + 4096).max(edge0));
        }
    }
    assert!(
        last > edge0,
        "past the first edge, 4 kB beyond what was taken"
    );
    // the room comes back: a window update at once
    t.c.set_window(128 * 1024, t.now);
    let o = t.out();
    assert_eq!(o.len(), 1, "a window update");
    let edge = o[0].seg.ack + (u32::from(o[0].seg.window) << 2);
    assert_eq!(edge, IRS + 1 + 120 * 1400 + 128 * 1024);
}

/// The window follows the round trip: a near peer gets `window`, a far one `window_rate` ×
/// the shortest round trip (up to `window_max`, which the scale offered fits); a reader's
/// limit still applies on top.
#[test]
fn the_window_grows_with_the_round_trip_within_its_bounds() {
    let c = Config {
        window: 24 * 1024,
        window_rate: 600_000,
        window_max: 96 * 1024,
        park_hard: 6,
        ..Config::default()
    };
    // (the scale is offered for the largest window; the SYN offers the smallest)
    assert_eq!(c.wscale(), 1);
    let w_after = |rtt: u64| {
        let mut t = T::new(c, 4096);
        let syn = t.out();
        assert_eq!(syn[0].seg.wscale, Some(1));
        assert_eq!(syn[0].seg.window, 24 * 1024);
        t.now += rtt;
        t.input(peer_seg(
            IRS,
            ISS + 1,
            SYN | ACK,
            64_000,
            &[],
            Some((1400, 7)),
        ));
        assert_eq!(t.c.rtt_min(), Some(rtt));
        let o = t.out();
        (t, u32::from(o[0].seg.window) << 1)
    };
    // 9 ms: 5.4 kB, so the floor
    assert_eq!(w_after(9).1, 24 * 1024);
    // 110 ms: 66 kB
    let (mut t, w) = w_after(110);
    assert_eq!(w, 66_000);
    // a call's reader limits it; the edge stays where it was
    t.c.set_window(8 * 1024, t.now);
    assert_eq!(t.c.window(), 8 * 1024);
    t.c.set_window(u32::MAX, t.now);
    assert_eq!(t.c.window(), 66_000);
    // 400 ms: the ceiling
    assert_eq!(w_after(400).1, 96 * 1024);
    // no rate: the window is a constant
    let mut t = T::new(
        Config {
            window_rate: 0,
            ..c
        },
        4096,
    );
    let _ = t.out();
    t.now += 110;
    t.input(peer_seg(
        IRS,
        ISS + 1,
        SYN | ACK,
        64_000,
        &[],
        Some((1400, 7)),
    ));
    assert_eq!(t.c.window(), 24 * 1024);
}

fn store_cfg() -> Config {
    Config { store: 8, ..cfg() }
}

/// With a store, what arrives ahead of a gap is kept as a copy: the radio's frame goes back at
/// once, SACK reports it, and the filled gap is acknowledged and read in order.
#[test]
fn out_of_order_is_kept_as_copies_and_frees_the_radio() {
    let mut t = T::new(store_cfg(), 4096);
    t.establish(Some(7));
    let base = t.pseq;
    let segs: Vec<Vec<u8>> = (0..6).map(|i| payload(1400, 10 + i)).collect();
    for (i, p) in segs.iter().enumerate().skip(1) {
        let s = peer_seg(base + 1400 * i as u32, ISS + 1, ACK, 64_000, p, None);
        assert!(t.c.wants_copy(&s.0), "ahead of a gap: a copy");
        t.input_copying(s);
    }
    assert_eq!(t.freed, 5, "every frame went back to the radio");
    assert_eq!(t.c.radio_held(), 0);
    assert_eq!(t.c.copies_stored(), 5);
    assert_eq!(t.c.stats.ooo_kept, 5);
    let o = t.out();
    assert_eq!(
        o.last().unwrap().seg.sack1,
        Some((base + 1400, base + 6 * 1400))
    );
    // the gap is filled (in its frame: in order, the park has room)
    let s = peer_seg(base, ISS + 1, ACK, 64_000, &segs[0], None);
    assert!(!t.c.wants_copy(&s.0));
    t.input_copying(s);
    assert_eq!(t.c.radio_held(), 1);
    let o = t.out();
    assert_eq!(o.last().unwrap().seg.ack, base + 6 * 1400);
    assert_eq!(o.last().unwrap().seg.sack1, None);
    assert_eq!(t.read_all(), segs.concat());
    assert_eq!(t.c.radio_held(), 0);
    assert_eq!(t.c.copies_stored(), 0);
}

/// In order while `park_hard` of the radio's frames are held: kept as copies behind the park and
/// acknowledged (not dropped); the reader gets everything in order, the FIN last.
#[test]
fn in_order_behind_a_full_park_is_kept_as_copies() {
    let mut t = T::new(store_cfg(), 4096);
    t.establish(Some(7));
    let segs: Vec<Vec<u8>> = (0..20).map(|i| payload(1000, 30 + i)).collect();
    for p in &segs {
        let s = peer_seg(t.pseq, ISS + 1, ACK, 64_000, p, None);
        t.pseq += p.len() as u32;
        t.input_copying(s);
    }
    // 6 frames parked (park_hard) and 10 copies after them (the park holds 16), 4 copies in
    // the store; all acknowledged
    assert_eq!(t.c.parked(), 16);
    assert_eq!(t.c.radio_held(), 6);
    assert_eq!(t.c.copies_stored(), 4);
    assert_eq!(t.c.stats.spilled, 4);
    assert_eq!(t.c.stats.copied, 14);
    assert_eq!(t.c.stats.overflow_dropped, 0);
    assert_eq!(t.c.parked_bytes(), 20_000);
    let o = t.out();
    assert_eq!(o.last().unwrap().seg.ack, t.pseq);
    // the FIN, in order behind the store
    t.input(peer_seg(t.pseq, ISS + 1, ACK | FIN, 64_000, &[], None));
    assert_eq!(t.c.state(), State::CloseWait);
    // a little at a time: the store moves into the park as the reader takes
    let mut got = Vec::new();
    let mut buf = [0u8; 700];
    loop {
        match t.c.recv(&mut buf, t.now, &mut |_f| {}) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(e) => panic!("{e:?} after {} B", got.len()),
        }
    }
    assert_eq!(got, segs.concat());
    assert_eq!(t.c.copies_stored(), 0);
    assert_eq!(t.c.radio_held(), 0);
}

/// The store full of copies: what does not fit is handled as without a store (kept in its
/// frame within the limits, or dropped and sent again).
#[test]
fn a_full_store_falls_back_to_frames_then_drops() {
    let mut t = T::new(Config { store: 3, ..cfg() }, 4096);
    t.establish(Some(7));
    let base = t.pseq;
    for i in 1..=12u32 {
        t.input_copying(peer_seg(
            base + i * 100,
            ISS + 1,
            ACK,
            64_000,
            &payload(100, i as u8),
            None,
        ));
    }
    // 3 copies, then the radio's frames up to park_hard (6), the rest dropped
    assert_eq!(t.c.copies_stored(), 3);
    assert_eq!(t.c.radio_held(), 6);
    assert_eq!(t.c.stats.ooo_kept, 9);
    assert_eq!(t.c.stats.ooo_dropped, 3);
    // the gap is filled: everything up to the first drop arrives in order
    t.input_copying(peer_seg(base, ISS + 1, ACK, 64_000, &payload(100, 0), None));
    let got = t.read_all();
    assert_eq!(got.len() % 100, 0);
    assert_eq!(&got[..100], &payload(100, 0)[..]);
    assert_eq!(&got[100..200], &payload(100, 1)[..]);
    let o = t.out();
    assert_eq!(
        o.last().unwrap().seg.ack,
        base + got.len() as u32,
        "acknowledged what was read"
    );
}

/// A stream through a peer that loses and reorders, into a slow reader with a small park and a
/// store of copies: everything arrives once, in order, and the radio's frames held never pass
/// `park_hard`.
#[test]
fn a_lossy_reordering_stream_into_a_slow_reader_with_a_store() {
    let c = Config {
        store: 32,
        park_hard: 6,
        ..Config::default()
    };
    let mut t = T::new(c, 4096);
    t.establish(Some(7));
    let msg = payload(600_000, 9);
    let base = t.pseq;
    let mut rng = 0x1234_5678u32;
    let mut rand = move || {
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        rng
    };
    let mut got: Vec<u8> = Vec::new();
    let mut acked = base;
    let mut edge = base + 24 * 1460;
    let mut rounds = 0;
    while got.len() < msg.len() {
        rounds += 1;
        assert!(rounds < 20_000, "stuck at {} B", got.len());
        // the peer: what the window allows from the cumulative ACK, by segments, some lost,
        // in a shuffled order (holes it learns of are sent again from `acked` each round)
        let mut batch: Vec<u32> = Vec::new();
        let mut off = acked;
        while (off.wrapping_sub(edge) as i32) < 0 && batch.len() < 24 {
            if (off - base) as usize >= msg.len() {
                break;
            }
            batch.push(off);
            off += 1460;
        }
        for i in (1..batch.len()).rev() {
            if rand() % 4 == 0 {
                batch.swap(i, i - 1);
            }
        }
        for seq in batch {
            if rand() % 9 == 0 {
                continue;
            }
            let at = (seq - base) as usize;
            let p = &msg[at..(at + 1460).min(msg.len())];
            t.input_copying(peer_seg(seq, ISS + 1, ACK, 64_000, p, None));
            assert!(t.c.radio_held() <= 6);
        }
        // the slow reader takes a little
        let mut buf = [0u8; 3000];
        if let Ok(n) = t.c.recv(&mut buf, t.now, &mut |_f| {}) {
            got.extend_from_slice(&buf[..n]);
        }
        t.now += 5;
        for o in t.out() {
            acked = o.seg.ack;
            edge = o.seg.ack + (u32::from(o.seg.window) << 2);
        }
    }
    assert_eq!(got, msg);
    assert!(t.c.stats.copied > 0 && t.c.stats.spilled > 0 && t.c.stats.ooo_kept > 0);
}
