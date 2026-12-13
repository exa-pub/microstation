//! Ethernet II / IPv4 / TCP / UDP / ICMP / ARP headers: what a received frame says, and frames
//! to send.
//!
//! Only what a client-only station over IPv4 needs: no IP options are written (they are skipped
//! when read), fragments are not reassembled (a fragment is nobody's), the TCP options read and
//! written are MSS, window scale, SACK and end/no-op, and of ICMP only the echo request is read.

/// Length of an Ethernet II header.
pub const ETH_HDR: usize = 14;
/// Length of the IPv4 header this crate writes (no options).
pub const IP_HDR: usize = 20;
/// Length of a TCP header without options.
pub const TCP_HDR: usize = 20;

/// Length of a UDP header.
pub const UDP_HDR: usize = 8;

pub const ETHERTYPE_IPV4: u16 = 0x0800;
pub const ETHERTYPE_ARP: u16 = 0x0806;

/// TCP flags.
pub const FIN: u8 = 0x01;
pub const SYN: u8 = 0x02;
pub const RST: u8 = 0x04;
pub const PSH: u8 = 0x08;
pub const ACK: u8 = 0x10;

/// An IPv4 address as four bytes, network order.
pub type Ip = [u8; 4];

/// A received TCP segment: header fields, and where its payload lies in the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    pub src: Ip,
    pub dst: Ip,
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    /// The window field as sent (not scaled).
    pub window: u16,
    /// MSS option (SYN only).
    pub mss: Option<u16>,
    /// Window scale option (SYN only).
    pub wscale: Option<u8>,
    /// SACK permitted (SYN only).
    pub sack_ok: bool,
    /// The first SACK block, if any (what a peer of ours would read; for tests).
    pub sack1: Option<(u32, u32)>,
    /// Payload: `frame[start..end]`.
    pub start: usize,
    pub end: usize,
}

impl Segment {
    pub fn len(&self) -> usize {
        self.end - self.start
    }

    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    pub fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }

    /// Sequence space the segment takes: payload, SYN and FIN.
    pub fn seq_len(&self) -> u32 {
        self.len() as u32 + u32::from(self.has(SYN)) + u32::from(self.has(FIN))
    }
}

/// A received UDP datagram: addresses, ports, and where its payload lies in the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Datagram {
    pub src: Ip,
    pub dst: Ip,
    pub src_port: u16,
    pub dst_port: u16,
    /// Payload: `frame[start..end]`.
    pub start: usize,
    pub end: usize,
}

/// What a received Ethernet frame is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A whole (unfragmented) TCP segment over IPv4 whose checksums are right.
    Tcp(Segment),
    /// An IPv4 frame with protocol 6 that is not a usable segment (a fragment, a bad checksum,
    /// a truncated header): nobody should see it.
    BadTcp,
    /// A whole UDP datagram over IPv4 whose checksums are right (or absent).
    Udp(Datagram),
    /// An ICMP echo request (a ping) whose checksums are right: [`echo_reply`] answers it.
    Ping { src: Ip, dst: Ip },
    /// An ARP packet for IPv4 over Ethernet: the sender's addresses.
    Arp {
        op: u16,
        sender_mac: [u8; 6],
        sender_ip: Ip,
        target_ip: Ip,
    },
    /// Anything else.
    Other,
}

fn be16(b: &[u8], i: usize) -> u16 {
    u16::from_be_bytes([b[i], b[i + 1]])
}

fn be32(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// Classify a received Ethernet frame. TCP checksums are verified (a pass over the payload).
pub fn classify(frame: &[u8]) -> Kind {
    if frame.len() < ETH_HDR {
        return Kind::Other;
    }
    match be16(frame, 12) {
        ETHERTYPE_IPV4 => classify_ipv4(frame),
        ETHERTYPE_ARP => classify_arp(&frame[ETH_HDR..]),
        _ => Kind::Other,
    }
}

fn classify_arp(a: &[u8]) -> Kind {
    // htype 1 (Ethernet), ptype IPv4, hlen 6, plen 4
    if a.len() < 28 || be16(a, 0) != 1 || be16(a, 2) != ETHERTYPE_IPV4 || a[4] != 6 || a[5] != 4 {
        return Kind::Other;
    }
    let mut sender_mac = [0; 6];
    sender_mac.copy_from_slice(&a[8..14]);
    Kind::Arp {
        op: be16(a, 6),
        sender_mac,
        sender_ip: [a[14], a[15], a[16], a[17]],
        target_ip: [a[24], a[25], a[26], a[27]],
    }
}

fn classify_ipv4(frame: &[u8]) -> Kind {
    let ip = &frame[ETH_HDR..];
    if ip.len() < IP_HDR || ip[0] >> 4 != 4 {
        return Kind::Other;
    }
    let ihl = usize::from(ip[0] & 0x0f) * 4;
    let total = usize::from(be16(ip, 2));
    // more fragments, or an offset: not a whole packet
    let frag = be16(ip, 6);
    let whole = ihl >= IP_HDR
        && total >= ihl
        && total <= ip.len()
        && frag & 0x3fff == 0
        && checksum(0, &ip[..ihl]) == 0;
    let src = [ip[12], ip[13], ip[14], ip[15]];
    let dst = [ip[16], ip[17], ip[18], ip[19]];
    match ip[9] {
        6 if whole && total >= ihl + TCP_HDR => classify_tcp(src, dst, ihl, &ip[ihl..total]),
        6 => Kind::BadTcp,
        17 if whole => classify_udp(src, dst, ihl, &ip[ihl..total]),
        // an echo request (type 8, code 0) with its checksum right
        1 if whole && total >= ihl + 8 && ip[ihl] == 8 && ip[ihl + 1] == 0 => {
            if checksum(0, &ip[ihl..total]) == 0 {
                Kind::Ping { src, dst }
            } else {
                Kind::Other
            }
        }
        _ => Kind::Other,
    }
}

fn classify_udp(src: Ip, dst: Ip, ihl: usize, udp: &[u8]) -> Kind {
    if udp.len() < UDP_HDR {
        return Kind::Other;
    }
    let len = usize::from(be16(udp, 4));
    if len < UDP_HDR || len > udp.len() {
        return Kind::Other;
    }
    let udp = &udp[..len];
    // (0: the sender computed none)
    if be16(udp, 6) != 0 && checksum(pseudo(src, dst, 17, len), udp) != 0 {
        return Kind::Other;
    }
    let start = ETH_HDR + ihl + UDP_HDR;
    Kind::Udp(Datagram {
        src,
        dst,
        src_port: be16(udp, 0),
        dst_port: be16(udp, 2),
        start,
        end: start + len - UDP_HDR,
    })
}

fn classify_tcp(src: Ip, dst: Ip, ihl: usize, tcp: &[u8]) -> Kind {
    let doff = usize::from(tcp[12] >> 4) * 4;
    if doff < TCP_HDR || doff > tcp.len() {
        return Kind::BadTcp;
    }
    if checksum(pseudo(src, dst, 6, tcp.len()), tcp) != 0 {
        return Kind::BadTcp;
    }
    let (mut mss, mut wscale, mut sack_ok, mut sack1) = (None, None, false, None);
    let mut o = &tcp[TCP_HDR..doff];
    while let Some(&kind) = o.first() {
        match kind {
            0 => break,
            1 => o = &o[1..],
            _ => {
                let Some(&len) = o.get(1) else { break };
                let len = usize::from(len);
                if len < 2 || len > o.len() {
                    break;
                }
                match (kind, len) {
                    (2, 4) => mss = Some(be16(o, 2)),
                    (3, 3) => wscale = Some(o[2]),
                    (4, 2) => sack_ok = true,
                    (5, l) if l >= 10 => sack1 = Some((be32(o, 2), be32(o, 6))),
                    _ => {}
                }
                o = &o[len..];
            }
        }
    }
    let start = ETH_HDR + ihl + doff;
    Kind::Tcp(Segment {
        src,
        dst,
        src_port: be16(tcp, 0),
        dst_port: be16(tcp, 2),
        seq: be32(tcp, 4),
        ack: be32(tcp, 8),
        flags: tcp[13],
        window: be16(tcp, 14),
        mss,
        wscale,
        sack_ok,
        sack1,
        start,
        end: ETH_HDR + ihl + tcp.len(),
    })
}

/// The pseudo-header's part of a TCP or UDP checksum (not folded).
fn pseudo(src: Ip, dst: Ip, proto: u8, len: usize) -> u32 {
    u32::from(be16(&src, 0))
        + u32::from(be16(&src, 2))
        + u32::from(be16(&dst, 0))
        + u32::from(be16(&dst, 2))
        + u32::from(proto)
        + len as u32
}

/// Write an IPv4 header without options (don't fragment, TTL 64) into `out[..IP_HDR]`.
fn write_ip(out: &mut [u8], src: Ip, dst: Ip, proto: u8, total: usize, ip_id: u16) {
    let ip = &mut out[..IP_HDR];
    ip[0] = 0x45;
    ip[1] = 0;
    ip[2..4].copy_from_slice(&(total as u16).to_be_bytes());
    ip[4..6].copy_from_slice(&ip_id.to_be_bytes());
    ip[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
    ip[8] = 64;
    ip[9] = proto;
    ip[10..12].fill(0);
    ip[12..16].copy_from_slice(&src);
    ip[16..20].copy_from_slice(&dst);
    let c = checksum(0, ip);
    ip[10..12].copy_from_slice(&c.to_be_bytes());
}

/// The Internet checksum of `data` (RFC 1071), starting from the unfolded sum `init`: 0 when
/// the data carries a correct checksum.
///
/// The word-aligned middle is summed as 32-bit words as the core loads them (little-endian on
/// the ESP32, which has no unaligned loads): the sum of byte pairs in either order is the
/// other's byte swap (RFC 1071 §2(B)). Head and tail go pair by pair.
pub fn checksum(init: u32, data: &[u8]) -> u16 {
    // SAFETY: u32 has no invalid bit patterns
    let (head, body, tail) = unsafe { data.align_to::<u32>() };
    let odd = head.len() % 2 == 1;
    let mut sum = u64::from(init) + sum_pairs(head);
    let mut b: u64 = 0;
    for w in body {
        b += u64::from(u32::from_le(*w));
    }
    // (pairs read little-endian are swapped pairs; from an odd start they are the right ones)
    let b = fold(b);
    sum += u64::from(if odd { b } else { b.swap_bytes() });
    let t = fold(sum_pairs(tail));
    sum += u64::from(if odd { t.swap_bytes() } else { t });
    !fold(sum)
}

/// Big-endian byte pairs from the start of `data` (a last odd byte is a high byte).
fn sum_pairs(data: &[u8]) -> u64 {
    let mut sum = 0u64;
    let (pairs, rest) = data.as_chunks::<2>();
    for p in pairs {
        sum += u64::from(u16::from_be_bytes(*p));
    }
    if let [last] = rest {
        sum += u64::from(*last) << 8;
    }
    sum
}

fn fold(mut sum: u64) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}

/// The header fields of a segment to send.
#[derive(Clone, Copy, Debug)]
pub struct Header {
    pub src: Ip,
    pub dst: Ip,
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    /// SYN options: MSS and window scale (SACK permitted goes with them).
    pub syn_opts: Option<(u16, u8)>,
    /// SACK blocks (left, right edge) of an ACK: the first `n_sack` count.
    pub sack: [(u32, u32); 3],
    pub n_sack: u8,
}

impl Header {
    /// Bytes of IPv4 and TCP header before the payload.
    pub fn len(&self) -> usize {
        IP_HDR
            + TCP_HDR
            + if self.syn_opts.is_some() {
                12
            } else if self.n_sack > 0 {
                4 + 8 * usize::from(self.n_sack)
            } else {
                0
            }
    }

    pub fn is_empty(&self) -> bool {
        false
    }

    /// Write the IPv4 and TCP headers into `out` (which starts at the IP header), the payload
    /// of `payload_len` bytes being in place behind them already; both checksums are filled
    /// in. Returns the IP packet's length.
    pub fn write(&self, out: &mut [u8], payload_len: usize, ip_id: u16) -> usize {
        let hl = self.len();
        let total = hl + payload_len;
        write_ip(out, self.src, self.dst, 6, total, ip_id);
        let tcp = &mut out[IP_HDR..total];
        tcp[0..2].copy_from_slice(&self.src_port.to_be_bytes());
        tcp[2..4].copy_from_slice(&self.dst_port.to_be_bytes());
        tcp[4..8].copy_from_slice(&self.seq.to_be_bytes());
        tcp[8..12].copy_from_slice(&self.ack.to_be_bytes());
        let doff = (hl - IP_HDR) / 4;
        tcp[12] = (doff as u8) << 4;
        tcp[13] = self.flags;
        tcp[14..16].copy_from_slice(&self.window.to_be_bytes());
        tcp[16..20].fill(0); // checksum, urgent pointer
        if let Some((mss, ws)) = self.syn_opts {
            tcp[20..32].copy_from_slice(&[
                2,
                4,
                (mss >> 8) as u8,
                mss as u8,
                1,
                3,
                3,
                ws,
                1,
                1,
                4,
                2,
            ]);
        } else if self.n_sack > 0 {
            let n = usize::from(self.n_sack);
            tcp[20..24].copy_from_slice(&[1, 1, 5, 2 + 8 * n as u8]);
            for (i, (l, r)) in self.sack[..n].iter().enumerate() {
                tcp[24 + 8 * i..28 + 8 * i].copy_from_slice(&l.to_be_bytes());
                tcp[28 + 8 * i..32 + 8 * i].copy_from_slice(&r.to_be_bytes());
            }
        }
        let c = checksum(pseudo(self.src, self.dst, 6, tcp.len()), tcp);
        tcp[16..18].copy_from_slice(&c.to_be_bytes());
        total
    }
}

/// Write an Ethernet II header.
pub fn write_eth(out: &mut [u8], dst: [u8; 6], src: [u8; 6], ethertype: u16) {
    out[0..6].copy_from_slice(&dst);
    out[6..12].copy_from_slice(&src);
    out[12..14].copy_from_slice(&ethertype.to_be_bytes());
}

/// An ARP request for `target` (Ethernet frame, 42 bytes) into `out`; returns its length.
pub fn write_arp_request(out: &mut [u8], mac: [u8; 6], ip: Ip, target: Ip) -> usize {
    write_arp(out, 1, mac, ip, [0xff; 6], [0; 6], target)
}

/// The ARP reply to `asker` (`asker_mac`) that `ip` is at `mac` (Ethernet frame, 42 bytes).
pub fn write_arp_reply(
    out: &mut [u8],
    mac: [u8; 6],
    ip: Ip,
    asker_mac: [u8; 6],
    asker: Ip,
) -> usize {
    write_arp(out, 2, mac, ip, asker_mac, asker_mac, asker)
}

fn write_arp(
    out: &mut [u8],
    op: u8,
    mac: [u8; 6],
    ip: Ip,
    eth_dst: [u8; 6],
    target_mac: [u8; 6],
    target: Ip,
) -> usize {
    write_eth(out, eth_dst, mac, ETHERTYPE_ARP);
    let a = &mut out[ETH_HDR..ETH_HDR + 28];
    a[0..8].copy_from_slice(&[0, 1, 8, 0, 6, 4, 0, op]);
    a[8..14].copy_from_slice(&mac);
    a[14..18].copy_from_slice(&ip);
    a[18..24].copy_from_slice(&target_mac);
    a[24..28].copy_from_slice(&target);
    ETH_HDR + 28
}

/// A UDP datagram whose payload of `payload_len` bytes is in place at
/// `out[ETH_HDR + IP_HDR + UDP_HDR..]` already: the Ethernet, IPv4 and UDP headers are written
/// in front of it (checksums filled in). Returns the frame's length.
#[allow(clippy::too_many_arguments)]
pub fn write_udp(
    out: &mut [u8],
    (src_mac, dst_mac): ([u8; 6], [u8; 6]),
    (src, src_port): (Ip, u16),
    (dst, dst_port): (Ip, u16),
    payload_len: usize,
    ip_id: u16,
) -> usize {
    write_eth(out, dst_mac, src_mac, ETHERTYPE_IPV4);
    let len = UDP_HDR + payload_len;
    write_ip(&mut out[ETH_HDR..], src, dst, 17, IP_HDR + len, ip_id);
    let udp = &mut out[ETH_HDR + IP_HDR..ETH_HDR + IP_HDR + len];
    udp[0..2].copy_from_slice(&src_port.to_be_bytes());
    udp[2..4].copy_from_slice(&dst_port.to_be_bytes());
    udp[4..6].copy_from_slice(&(len as u16).to_be_bytes());
    udp[6..8].fill(0);
    let c = match checksum(pseudo(src, dst, 17, len), udp) {
        // (a computed 0 is sent as all ones: 0 means "none")
        0 => 0xffff,
        c => c,
    };
    udp[6..8].copy_from_slice(&c.to_be_bytes());
    ETH_HDR + IP_HDR + len
}

/// Turn a received echo request ([`Kind::Ping`]) into its reply, in place: addresses swapped
/// (Ethernet and IP; `mac` is ours), type 0, checksums. Returns the frame's length.
pub fn echo_reply(frame: &mut [u8], mac: [u8; 6]) -> usize {
    let mut peer = [0; 6];
    peer.copy_from_slice(&frame[6..12]);
    write_eth(frame, peer, mac, ETHERTYPE_IPV4);
    let ip = &mut frame[ETH_HDR..];
    let ihl = usize::from(ip[0] & 0x0f) * 4;
    let total = usize::from(be16(ip, 2));
    let (src, dst) = (
        [ip[12], ip[13], ip[14], ip[15]],
        [ip[16], ip[17], ip[18], ip[19]],
    );
    let id = be16(ip, 4);
    // (the request's IP options are not repeated)
    ip.copy_within(ihl..total, IP_HDR);
    let total = total - ihl + IP_HDR;
    write_ip(ip, dst, src, 1, total, id);
    let icmp = &mut ip[IP_HDR..total];
    icmp[0] = 0;
    icmp[2..4].fill(0);
    let c = checksum(0, icmp);
    icmp[2..4].copy_from_slice(&c.to_be_bytes());
    ETH_HDR + total
}

/// Sequence numbers compared modulo 2^32.
#[inline]
pub fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[inline]
pub fn seq_le(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) <= 0
}
