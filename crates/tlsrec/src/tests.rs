//! Unit tests: RFC 8448's key derivations, RFC 8439's AEAD, and the reader against the writer
//! in every split.
extern crate std;
use std::vec;
use std::vec::Vec;

use crate::rx::{CT_APPLICATION_DATA, CT_HANDSHAKE};
use crate::*;

fn h(s: &str) -> Vec<u8> {
    let s: std::string::String = s.split_whitespace().collect();
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn secret(s: &str) -> Secret {
    h(s).try_into().unwrap()
}

/// RFC 8448 §3 (simple 1-RTT handshake): the traffic keys of its secrets. (Its suite is
/// AES-128-GCM-SHA256, so keys are 16 bytes; the derivation is the same.)
#[test]
fn rfc8448_traffic_keys() {
    let cases = [
        (
            "b67b7d690cc16c4e75e54213cb2d37b4e9c912bcded9105d42befd59d391ad38",
            "3fce516009c21727d0f2e4e86ee403bc",
            "5d313eb2671276ee13000b30",
        ),
        (
            "a11af9f05531f856ad47116b45a950328204b4f44bfb6b3a4b4f1f3fcb631643",
            "9f02283b6c9c07efc26bb9f2ac92e356",
            "cf782b88dd83549aadf1e984",
        ),
        (
            "9e40646ce79a7f9dc05af8889bce6552875afa0b06df0087f792ebb7c17504a5",
            "17422dda596ed5d9acd890e3c63f5051",
            "5b78923dee08579033e523d9",
        ),
    ];
    for (s, key, iv) in cases {
        let s = secret(s);
        let mut k = [0u8; 16];
        let mut i = [0u8; 12];
        expand_label(&s, b"key", b"", &mut k);
        expand_label(&s, b"iv", b"", &mut i);
        assert_eq!(k.to_vec(), h(key));
        assert_eq!(i.to_vec(), h(iv));
    }
}

/// The AEAD the simple way (block by block, then the tag over the ciphertext): what the
/// one-pass sealing must equal.
fn seal_reference(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], data: &mut [u8]) -> [u8; 16] {
    use chachapoly::{block, poly_blocks, poly_key, poly_tag};
    let mut w = [0u32; 16];
    block(&chachapoly::state(key, 0, nonce), &mut w);
    let otk: Vec<u8> = w.iter().take(8).flat_map(|x| x.to_le_bytes()).collect();
    let (r, s) = poly_key(&otk);
    let mut st = chachapoly::state(key, 1, nonce);
    for chunk in data.chunks_mut(64) {
        block(&st, &mut w);
        st[12] = st[12].wrapping_add(1);
        for (j, b) in chunk.iter_mut().enumerate() {
            *b ^= (w[j / 4] >> (8 * (j % 4))) as u8;
        }
    }
    let mut mac = aad.to_vec();
    mac.resize(aad.len().div_ceil(16) * 16, 0);
    mac.extend_from_slice(data);
    mac.resize(mac.len().div_ceil(16) * 16, 0);
    mac.extend_from_slice(&(aad.len() as u64).to_le_bytes());
    mac.extend_from_slice(&(data.len() as u64).to_le_bytes());
    let mut acc = [0u32; 5];
    poly_blocks(&r, &mut acc, &mac);
    poly_tag(&acc, &s)
}

/// Sealing in place equals the reference at every alignment and at lengths around the
/// 64-byte blocks.
#[test]
fn seal_in_place_at_every_alignment() {
    let key = [7u8; 32];
    let nonce = [9u8; 12];
    let aad = [23u8, 3, 3, 0, 99];
    let mut buf = vec![0u8; 708];
    for off in 0..4 {
        for len in (0..300).chain([511, 512, 513, 640, 695]) {
            let plain: Vec<u8> = (0..len).map(|i| (i * 31 + off) as u8).collect();
            let mut want = plain.clone();
            let want_tag = seal_reference(&key, &nonce, &aad, &mut want);
            buf.fill(0xa5);
            let d = &mut buf[4 + off..4 + off + len];
            d.copy_from_slice(&plain);
            let tag = tx::seal_in_place(&key, &nonce, &aad, d);
            assert_eq!(&d[..], &want[..], "offset {off} length {len}");
            assert_eq!(tag, want_tag, "offset {off} length {len}");
            // (nothing around the data is touched)
            assert!(buf[..4 + off].iter().all(|&b| b == 0xa5));
            assert!(buf[4 + off + len..].iter().all(|&b| b == 0xa5));
        }
    }
}

/// RFC 8439 §2.8.2.
#[test]
fn rfc8439_aead() {
    let key: [u8; 32] = h("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")
        .try_into()
        .unwrap();
    let nonce: [u8; 12] = h("070000004041424344454647").try_into().unwrap();
    let aad = h("50515253c0c1c2c3c4c5c6c7");
    let mut data = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.".to_vec();
    let tag = tx::seal_in_place(&key, &nonce, &aad, &mut data);
    assert_eq!(
        data,
        h("d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d63dbea45e8ca9671282fafb69da92728b
           1a71de0a9e060b2905d6a5b67ecd3b3692ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc
           3ff4def08e4b7a9de576d26586cec64b6116")
    );
    assert_eq!(tag.to_vec(), h("1ae10b594f09e26a7e902ecbd0600691"));
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }
}

std::thread_local! {
    /// Tickets handed up by `read_all` (`Out::Tickets`).
    static TICKETS_SEEN: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
}

/// What a reader handed up, from a byte stream fed in pieces of the given sizes.
fn read_all(
    secret: &Secret,
    wire: &[u8],
    piece: &mut dyn FnMut() -> usize,
) -> (Vec<u8>, Result<bool, Error>, Reader) {
    let mut r = Reader::new(secret);
    let mut out = Vec::new();
    let mut wire = wire.to_vec();
    let mut at = 0;
    while at < wire.len() {
        let n = piece().clamp(1, wire.len() - at);
        let seg = &mut wire[at..at + n];
        let mut i = 0;
        loop {
            match r.step(&mut seg[i..]) {
                Err(e) => return (out, Err(e), r),
                Ok((used, o)) => {
                    match o {
                        Out::None => {}
                        Out::Data { pre, at: a, len } => {
                            out.extend(pre.byte);
                            out.extend(std::iter::repeat_n(0, pre.zeros));
                            out.extend_from_slice(&seg[i + a..i + a + len]);
                        }
                        Out::Small(len) => out.extend_from_slice(r.small(len)),
                        Out::Tickets(n) => {
                            assert_eq!(r.tickets().count(), usize::from(n));
                            TICKETS_SEEN.with(|t| t.set(t.get() + u32::from(n)));
                        }
                        Out::Closed => return (out, Ok(true), r),
                    }
                    i += used;
                    if i == seg.len() {
                        break;
                    }
                }
            }
        }
        at += n;
    }
    (out, Ok(false), r)
}

fn record(w: &mut Writer, ty: u8, content: &[u8], wire: &mut Vec<u8>) {
    let mut buf = vec![0u8; content.len() + OVERHEAD];
    let n = w.seal(ty, content, &mut buf);
    wire.extend_from_slice(&buf[..n]);
}

fn padded(w: &mut Writer, ty: u8, content: &[u8], pad: usize, wire: &mut Vec<u8>) {
    let mut buf = vec![0u8; content.len() + OVERHEAD + pad];
    buf[5..5 + content.len()].copy_from_slice(content);
    buf[5 + content.len()] = ty;
    let n = w.seal_inner(content.len() + 1 + pad, &mut buf);
    wire.extend_from_slice(&buf[..n]);
}

/// Every kind of record, in every split: what is handed up is the application data, in order.
#[test]
fn reader_against_writer_in_pieces() {
    let s = secret("00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff");
    let mut rng = Lcg(3);
    let mut w = Writer::new(&s);
    let mut wire = Vec::new();
    let mut want = Vec::new();
    let add = |w: &mut Writer, wire: &mut Vec<u8>, want: &mut Vec<u8>, data: Vec<u8>| {
        record(w, CT_APPLICATION_DATA, &data, wire);
        want.extend_from_slice(&data);
    };
    let text = |rng: &mut Lcg, n: usize| -> Vec<u8> {
        (0..n).map(|_| b'A' + (rng.next() % 26) as u8).collect()
    };
    add(&mut w, &mut wire, &mut want, text(&mut rng, 16384));
    // two tickets in one record, then one across two records
    // (a well-formed ticket: lifetime 3600 s, age_add, no nonce, 27 bytes, no extensions)
    let mut nst = vec![4, 0, 0, 40, 0, 0, 0x0e, 0x10, 1, 2, 3, 4, 0, 0, 27];
    nst.extend(std::iter::repeat_n(9, 27));
    nst.extend([0, 0]);
    let two: Vec<u8> = nst.iter().chain(nst.iter()).copied().collect();
    record(&mut w, CT_HANDSHAKE, &two, &mut wire);
    record(&mut w, CT_HANDSHAKE, &nst[..10], &mut wire);
    record(&mut w, CT_HANDSHAKE, &nst[10..], &mut wire);
    add(&mut w, &mut wire, &mut want, text(&mut rng, 300));
    // binary data with zero runs across any split, streamed and short
    let mut bin: Vec<u8> = (0..5000)
        .map(|i| if i % 700 < 300 { 0 } else { rng.next() as u8 })
        .collect();
    bin[4999] = 0;
    bin[4998] = 0;
    add(&mut w, &mut wire, &mut want, bin.clone());
    add(&mut w, &mut wire, &mut want, vec![0, 0, 7, 0]);
    // padded: short and long
    padded(
        &mut w,
        CT_APPLICATION_DATA,
        b"short, padded",
        100,
        &mut wire,
    );
    want.extend_from_slice(b"short, padded");
    let long = text(&mut rng, 3000);
    padded(&mut w, CT_APPLICATION_DATA, &long, 2000, &mut wire);
    want.extend_from_slice(&long);
    // empty application data
    record(&mut w, CT_APPLICATION_DATA, &[], &mut wire);
    // the peer's KeyUpdate, asking for ours: the key changes after it
    let mut ku = vec![0u8; 64];
    let n = w.key_update(true, &mut ku);
    wire.extend_from_slice(&ku[..n]);
    add(&mut w, &mut wire, &mut want, text(&mut rng, 9000));
    let mut ku = vec![0u8; 64];
    let n = w.key_update(false, &mut ku);
    wire.extend_from_slice(&ku[..n]);
    add(&mut w, &mut wire, &mut want, text(&mut rng, 20));
    let mut cn = vec![0u8; 64];
    let n = w.close_notify(&mut cn);
    wire.extend_from_slice(&cn[..n]);

    for (name, mut piece) in [
        (
            "whole",
            std::boxed::Box::new(|| usize::MAX) as std::boxed::Box<dyn FnMut() -> usize>,
        ),
        ("1460", std::boxed::Box::new(|| 1460)),
        ("1", std::boxed::Box::new(|| 1)),
        ("7", std::boxed::Box::new(|| 7)),
        ("random", {
            let mut r = Lcg(5);
            std::boxed::Box::new(move || 1 + (r.next() % 1600) as usize)
        }),
    ] {
        TICKETS_SEEN.with(|t| t.set(0));
        let (got, end, mut r) = read_all(&s, &wire, &mut *piece);
        // (the two whole ones handed up; the one split across records only counted)
        assert_eq!(TICKETS_SEEN.with(|t| t.get()), 2, "{name}");
        assert_eq!(end, Ok(true), "{name}");
        assert!(
            got == want,
            "{name}: {} bytes against {}",
            got.len(),
            want.len()
        );
        assert!(r.take_update_request(), "{name}");
        assert!(!r.take_update_request(), "{name}");
        assert_eq!(r.stats.key_updates, 2, "{name}");
        assert_eq!(r.stats.tickets, 3, "{name}");
    }
}

/// A long record of another type than application data is an error (its start was handed up
/// as data already); so is an alert, and anything after close_notify.
#[test]
fn reader_errors() {
    let s = secret("ff112233445566778899aabbccddeeff00112233445566778899aabbccddee00");
    let mut w = Writer::new(&s);
    let mut wire = Vec::new();
    let mut big = vec![4u8, 0, 0x08, 0];
    big.extend(std::iter::repeat_n(1, 2048));
    record(&mut w, CT_HANDSHAKE, &big, &mut wire);
    let (_, end, _) = read_all(&s, &wire, &mut || 1000);
    assert_eq!(end, Err(Error::LongRecord(CT_HANDSHAKE)));

    let mut w = Writer::new(&s);
    let mut wire = Vec::new();
    record(&mut w, 21, &[2, 40], &mut wire);
    let (_, end, _) = read_all(&s, &wire, &mut || 1000);
    assert_eq!(end, Err(Error::Alert(40)));

    let mut w = Writer::new(&s);
    let mut wire = Vec::new();
    record(&mut w, CT_HANDSHAKE, &[13, 0, 0, 0], &mut wire);
    let (_, end, _) = read_all(&s, &wire, &mut || 1000);
    assert_eq!(end, Err(Error::Handshake(13)));

    let (_, end, _) = read_all(&s, &[22, 3, 3, 0, 20], &mut || 1000);
    assert_eq!(end, Err(Error::Header));
}

/// The next generation's secret moves the keys and restarts the sequence numbers.
#[test]
fn key_update_changes_keys() {
    let s = secret("00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff");
    let mut d = Direction::new(&s);
    let (k0, iv0) = (*d.key(), *d.iv());
    d.seq = 5;
    let n5 = d.nonce();
    assert_eq!(&n5[..11], &iv0[..11]);
    assert_eq!(n5[11], iv0[11] ^ 5);
    d.update();
    assert_eq!(d.seq, 0);
    assert_ne!(*d.key(), k0);
    let mut next = [0u8; 32];
    expand_label(&s, b"traffic upd", b"", &mut next);
    assert_eq!(*d.key(), *Direction::new(&next).key());
}

/// RFC 8448 §3: the server's NewSessionTicket and the PSK it stands for, from the resumption
/// master secret ("tls13 res master", expanded) and the ticket's nonce.
#[test]
fn rfc8448_ticket_and_psk() {
    use crate::ticket::Ticket;
    let msg = h("04 00 00 c9 00 00 00 1e fa d6 aa
         c5 02 00 00 00 b2 2c 03 5d 82 93 59 ee 5f f7 af 4e c9 00 00 00
         00 26 2a 64 94 dc 48 6d 2c 8a 34 cb 33 fa 90 bf 1b 00 70 ad 3c
         49 88 83 c9 36 7c 09 a2 be 78 5a bc 55 cd 22 60 97 a3 a9 82 11
         72 83 f8 2a 03 a1 43 ef d3 ff 5d d3 6d 64 e8 61 be 7f d6 1d 28
         27 db 27 9c ce 14 50 77 d4 54 a3 66 4d 4e 6d a4 d2 9e e0 37 25
         a6 a4 da fc d0 fc 67 d2 ae a7 05 29 51 3e 3d a2 67 7f a5 90 6c
         5b 3f 7d 8f 92 f2 28 bd a4 0d da 72 14 70 f9 fb f2 97 b5 ae a6
         17 64 6f ac 5c 03 27 2e 97 07 27 c6 21 a7 91 41 ef 5f 7d e6 50
         5e 5b fb c3 88 e9 33 43 69 40 93 93 4a e4 d3 57 00 08 00 2a 00
         04 00 00 04 00");
    assert_eq!(msg.len(), 205);
    let t = Ticket::parse(&msg[4..]).expect("parses");
    assert_eq!(t.lifetime, 30);
    assert_eq!(t.age_add, 0xfad6aac5);
    assert_eq!(t.nonce, &[0, 0]);
    assert_eq!(t.ticket.len(), 178);
    assert_eq!(&t.ticket[..4], &[0x2c, 0x03, 0x5d, 0x82]);
    assert_eq!(t.max_early_data, Some(1024));
    let rms = secret("7df235f2031d2a051287d02b0241b0bfdaf86cc856231f2d5aba46c434ec196c");
    assert_eq!(
        t.psk(&rms).to_vec(),
        h("4ecd0eb6ec3b4d87f5d6028f922ca4c5851a277fd41311c9e62d2c9492e1c4f3")
    );
    // the same message, delivered by the reader from a record
    let s = secret("00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff");
    let mut w = Writer::new(&s);
    let mut wire = Vec::new();
    record(&mut w, CT_HANDSHAKE, &msg, &mut wire);
    let mut r = Reader::new(&s);
    let (used, out) = r.step(&mut wire).unwrap();
    // (handed up at the record's end, before its tag)
    assert_eq!((used, out), (wire.len() - 16, Out::Tickets(1)));
    assert_eq!(r.tickets().next(), Some(t));
    // ... and gone after the next step
    let _ = r.step(&mut wire[used..]).unwrap();
    assert_eq!(r.tickets().count(), 0);
    assert!(r.at_boundary());
}

/// Malformed tickets do not parse (and a connection is not ended by one: the reader only
/// leaves them out).
#[test]
fn tickets_that_do_not_parse() {
    use crate::ticket::Ticket;
    let good = [0, 0, 0, 60, 0, 0, 0, 1, 1, 7, 0, 2, 0xaa, 0xbb, 0, 0];
    assert!(Ticket::parse(&good).is_some());
    for n in 0..good.len() {
        assert!(Ticket::parse(&good[..n]).is_none(), "cut at {n}");
    }
    let mut extra = good.to_vec();
    extra.push(0);
    assert!(Ticket::parse(&extra).is_none(), "trailing byte");
    let mut long = good;
    long[..4].copy_from_slice(&(crate::ticket::MAX_LIFETIME + 1).to_be_bytes());
    assert!(Ticket::parse(&long).is_none(), "over seven days");
    let empty = [0, 0, 0, 60, 0, 0, 0, 1, 0, 0, 0, 0, 0];
    assert!(Ticket::parse(&empty).is_none(), "an empty ticket");
    let bad_ext = [0, 0, 0, 60, 0, 0, 0, 1, 0, 0, 1, 5, 0, 3, 0, 42, 0];
    assert!(Ticket::parse(&bad_ext).is_none(), "a cut extension");

    // in a record with a good one: only the good one is handed up
    let s = secret("00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff");
    let mut w = Writer::new(&s);
    let mut content = vec![4, 0, 0, long.len() as u8];
    content.extend_from_slice(&long);
    content.extend_from_slice(&[4, 0, 0, good.len() as u8]);
    content.extend_from_slice(&good);
    let mut wire = Vec::new();
    record(&mut w, CT_HANDSHAKE, &content, &mut wire);
    record(&mut w, CT_APPLICATION_DATA, b"after", &mut wire);
    let mut r = Reader::new(&s);
    let (used, out) = r.step(&mut wire).unwrap();
    assert_eq!(out, Out::Tickets(2));
    assert_eq!(r.tickets().count(), 1);
    let (_, out) = r.step(&mut wire[used..]).unwrap();
    assert_eq!(out, Out::Small(5));
}

fn ticket(lifetime: u32, body: &[u8]) -> crate::ticket::Ticket<'_> {
    crate::ticket::Ticket {
        lifetime,
        age_add: 7,
        nonce: &[],
        ticket: body,
        max_early_data: None,
    }
}

/// The store: per host and port, the newest few, single use, never after the lifetime.
#[test]
fn ticket_store() {
    use crate::ticket::{Store, MARGIN_MS, MAX_HOST, MAX_TICKET, PER_HOST, SLOTS};
    // all zeros is the empty store
    let zeroed: Store = unsafe { core::mem::zeroed() };
    assert_eq!(zeroed.count("a", 443, 0), 0);
    let mut st = std::boxed::Box::new(Store::new());
    let psk = [5u8; 32];
    assert!(st.put("a.example", 443, 0x1303, &ticket(100, b"t1"), &psk, 1000));
    assert!(st.put("a.example", 443, 0x1303, &ticket(100, b"t2"), &psk, 2000));
    // only the newest PER_HOST stay
    assert!(st.put("a.example", 443, 0x1303, &ticket(100, b"t3"), &psk, 3000));
    assert_eq!(st.count("a.example", 443, 3000), PER_HOST);
    // other port, other host: their own
    assert!(st.put("a.example", 8443, 0x1303, &ticket(100, b"p"), &psk, 3000));
    assert!(st.put("b.example", 443, 0x1303, &ticket(100, b"b"), &psk, 3000));
    assert_eq!(st.count("b.example", 443, 3000), 1);
    // newest first, each once
    let got = |st: &mut Store, now| st.take("a.example", 443, now, |e| e.ticket().to_vec());
    assert_eq!(got(&mut st, 4000), Some(b"t3".to_vec()));
    let e = st
        .take("a.example", 443, 4000, |e| {
            (
                e.ticket().to_vec(),
                *e.psk(),
                e.age_add,
                e.received_ms,
                e.suite,
                e.lifetime,
            )
        })
        .unwrap();
    assert_eq!(e, (b"t2".to_vec(), psk, 7, 2000, 0x1303, 100));
    assert_eq!(got(&mut st, 4000), None);
    assert_eq!(st.count("a.example", 8443, 4000), 1);
    // not offered in the last MARGIN_MS of its lifetime, nor after it
    assert!(st.put("c.example", 443, 0x1303, &ticket(60, b"c"), &psk, 10_000));
    assert_eq!(st.count("c.example", 443, 70_000 - MARGIN_MS - 1), 1);
    assert_eq!(st.count("c.example", 443, 70_000 - MARGIN_MS), 0);
    assert_eq!(st.take("c.example", 443, 70_000, |_| ()), None);
    // a clock that went back (another boot's?) does not make a ticket usable
    assert!(st.put("c.example", 443, 0x1303, &ticket(60, b"c"), &psk, 10_000));
    assert_eq!(st.take("c.example", 443, 9_000, |_| ()), None);
    // not kept: lifetime 0, too long a ticket, too long a host name
    assert!(!st.put("d.example", 443, 0x1303, &ticket(0, b"d"), &psk, 0));
    let big = vec![1u8; MAX_TICKET + 1];
    assert!(!st.put("d.example", 443, 0x1303, &ticket(9, &big), &psk, 0));
    let name: std::string::String = std::iter::repeat_n('h', MAX_HOST + 1).collect();
    assert!(!st.put(&name, 443, 0x1303, &ticket(9, b"d"), &psk, 0));
    // full: the oldest goes
    let mut st = Store::new();
    for i in 0..SLOTS + 2 {
        let host = std::format!("h{i}.example");
        assert!(st.put(
            &host,
            443,
            0x1303,
            &ticket(100, b"x"),
            &psk,
            1000 + i as u64
        ));
    }
    assert_eq!(st.count("h0.example", 443, 2000), 0);
    assert_eq!(st.count("h1.example", 443, 2000), 0);
    for i in 2..SLOTS + 2 {
        assert_eq!(st.count(&std::format!("h{i}.example"), 443, 2000), 1);
    }
}

/// The fallback as the station runs it: a resumption that fails forgets the host's tickets, so
/// the retry is a full handshake; that connection's tickets are used next time; other hosts
/// keep theirs.
#[test]
fn ticket_fallback() {
    use crate::ticket::Store;
    let mut st = Store::new();
    let psk = [1u8; 32];
    for (host, t) in [("voice", b"v1"), ("voice", b"v2"), ("api", b"a1")] {
        assert!(st.put(host, 443, 0x1303, &ticket(3600, t), &psk, 0));
    }
    // a connection: the newest ticket offered; the handshake fails
    assert_eq!(
        st.take("voice", 443, 1000, |e| e.ticket().to_vec()),
        Some(b"v2".to_vec())
    );
    assert_eq!(st.forget("voice", 443), 1);
    // the retry finds none: a full handshake
    assert_eq!(st.take("voice", 443, 1000, |_| ()), None);
    // its tickets arrive and are offered by the next connection
    assert!(st.put("voice", 443, 0x1303, &ticket(3600, b"v3"), &psk, 2000));
    assert_eq!(
        st.take("voice", 443, 3000, |e| e.ticket().to_vec()),
        Some(b"v3".to_vec())
    );
    assert_eq!(st.count("api", 443, 3000), 1);
}
