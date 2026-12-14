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
                            out.extend(pre.lead);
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
    // (the end of the bytes: clean only between records)
    let end = r.end().map(|()| false);
    (out, end, r)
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
    // (handed up after the record's tag)
    assert_eq!((used, out), (wire.len(), Out::Tickets(1)));
    assert_eq!(r.tickets().next(), Some(t));
    assert!(r.at_boundary());
    // ... and gone after the next step
    let _ = r.step(&mut []).unwrap();
    assert_eq!(r.tickets().count(), 0);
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

/// RFC 8439 §2.8.2 and Appendix A.5 opened by the streaming [`Open`], the ciphertext split once
/// at every byte boundary (and into single bytes): the plaintext and the tag of the RFC.
#[test]
fn rfc8439_vectors_opened_in_every_split() {
    struct Vector {
        key: &'static str,
        nonce: &'static str,
        aad: &'static str,
        ct: &'static str,
        tag: &'static str,
    }
    let vectors = [
        Vector {
            key: "808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f",
            nonce: "070000004041424344454647",
            aad: "50515253c0c1c2c3c4c5c6c7",
            ct: "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d63dbea45e8ca9671282fafb69da92728b
                 1a71de0a9e060b2905d6a5b67ecd3b3692ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc
                 3ff4def08e4b7a9de576d26586cec64b6116",
            tag: "1ae10b594f09e26a7e902ecbd0600691",
        },
        Vector {
            key: "1c9240a5eb55d38af333888604f6b5f0473917c1402b80099dca5cbc207075c0",
            nonce: "000000000102030405060708",
            aad: "f33388860000000000004e91",
            ct: "64a0861575861af460f062c79be643bd5e805cfd345cf389f108670ac76c8cb24c6cfc18755d43eea09ee94e382d26b0
                 bdb7b73c321b0100d4f03b7f355894cf332f830e710b97ce98c8a84abd0b948114ad176e008d33bd60f982b1ff37c855
                 9797a06ef4f0ef61c186324e2b3506383606907b6a7c02b0f9f6157b53c867e4b9166c767b804d46a59b5216cde7a4e9
                 9040c5a40433225ee282a1b0a06c523eaf4534d7f83fa1155b0047718cbc546a0d072b04b3564eea1b422273f548271a
                 0bb2316053fa76991955ebd63159434ecebb4e466dae5a1073a6727627097a1049e617d91d361094fa68f0ff77987130
                 305beaba2eda04df997b714d6c6f2c29a6ad5cb4022b02709b",
            tag: "eead9d67890cbb22392336fea1851f38",
        },
    ];
    let plain_a5 = b"Internet-Drafts are draft documents valid for a maximum of six months and may be updated, replaced, or obsoleted by other documents at any time. It is inappropriate to use Internet-Drafts as reference material or to cite them other than as /\xe2\x80\x9cwork in progress./\xe2\x80\x9d";
    let plains: [&[u8]; 2] = [
        b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.",
        plain_a5,
    ];
    for (v, plain) in vectors.iter().zip(plains) {
        let key: [u8; 32] = h(v.key).try_into().unwrap();
        let nonce: [u8; 12] = h(v.nonce).try_into().unwrap();
        let (aad, ct, tag) = (h(v.aad), h(v.ct), h(v.tag));
        assert_eq!(ct.len(), plain.len());
        let mut splits: Vec<Vec<usize>> = (0..=ct.len()).map(|k| vec![k]).collect();
        splits.push((1..ct.len()).collect());
        for cuts in splits {
            // (the data at an odd address too: the one-pass blocks at every alignment)
            for off in 0..4 {
                let mut buf = vec![0u8; ct.len() + 4];
                buf[off..off + ct.len()].copy_from_slice(&ct);
                let d = &mut buf[off..off + ct.len()];
                let mut o = Open::new(&key, &nonce, &aad);
                let mut from = 0;
                for &c in cuts.iter().chain([&ct.len()]) {
                    o.open(&mut d[from..c]);
                    from = c;
                }
                assert_eq!(&d[..], plain, "cuts {cuts:?} offset {off}");
                assert_eq!(o.tag().to_vec(), tag, "cuts {cuts:?} offset {off}");
            }
        }
    }
}

/// The streaming opener equals the reference AEAD on random data in random pieces.
#[test]
fn open_equals_the_reference_in_random_pieces() {
    let mut rng = Lcg(11);
    for round in 0..300 {
        let len = (rng.next() % 2100) as usize;
        let key = [round as u8; 32];
        let nonce = [7u8; 12];
        let aad = [23u8, 3, 3, (len >> 8) as u8, len as u8];
        let plain: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        let mut ct = plain.clone();
        let tag = seal_reference(&key, &nonce, &aad, &mut ct);
        let mut o = Open::new(&key, &nonce, &aad);
        let mut at = 0;
        while at < len {
            let n = (1 + rng.next() as usize % 700).min(len - at);
            o.open(&mut ct[at..at + n]);
            at += n;
        }
        assert_eq!(ct, plain, "round {round}");
        assert_eq!(o.tag(), tag, "round {round}");
    }
}

/// One record of each kind (short, streamed with padding, streamed binary ending in zeros),
/// then close_notify.
fn three_records(s: &Secret) -> (Vec<u8>, Vec<u8>, [usize; 4]) {
    let mut w = Writer::new(s);
    let mut wire = Vec::new();
    let mut want = Vec::new();
    let mut ends = [0; 4];
    record(&mut w, CT_APPLICATION_DATA, b"short", &mut wire);
    want.extend_from_slice(b"short");
    ends[0] = wire.len();
    let long: Vec<u8> = (0..3000u32).map(|i| b'a' + (i % 26) as u8).collect();
    padded(&mut w, CT_APPLICATION_DATA, &long, 40, &mut wire);
    want.extend_from_slice(&long);
    ends[1] = wire.len();
    let mut bin: Vec<u8> = (0..2000u32).map(|i| (i * 7) as u8).collect();
    bin.extend([0, 0, 0]);
    record(&mut w, CT_APPLICATION_DATA, &bin, &mut wire);
    want.extend_from_slice(&bin);
    ends[2] = wire.len();
    let mut cn = vec![0u8; 64];
    let n = w.close_notify(&mut cn);
    wire.extend_from_slice(&cn[..n]);
    ends[3] = wire.len();
    (wire, want, ends)
}

/// Good records: the same output in every split, and every record's last data byte only after
/// its tag.
#[test]
fn good_records_and_the_last_byte_after_the_tag() {
    let s = secret("0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20");
    let (wire, want, ends) = three_records(&s);
    for piece in [1usize, 2, 15, 16, 17, 63, 64, 65, 1460, usize::MAX] {
        let (got, end, _) = read_all(&s, &wire, &mut || piece);
        assert_eq!(end, Ok(true), "pieces of {piece}");
        assert_eq!(got, want, "pieces of {piece}");
    }
    // fed up to just before each record's tag ends: the record's data short by its last byte
    // (all of it for the short record); with the tag's last byte, all of it
    let data_ends = [5, 3005, 5008];
    for (k, &end) in ends[..3].iter().enumerate() {
        let (got, r, _) = read_all(&s, &wire[..end - 1], &mut || 1000);
        let before = if k == 0 { 0 } else { data_ends[k - 1] };
        let short = if k == 0 { 0 } else { data_ends[k] - 1 };
        assert_eq!(
            got.len(),
            short.max(before),
            "record {k}, before its tag's last byte"
        );
        assert_eq!(r, Err(Error::Truncated), "record {k}");
        let (got, r, _) = read_all(&s, &wire[..end], &mut || 1000);
        assert_eq!(got.len(), data_ends[k], "record {k}, its tag in");
        assert_eq!(r, Ok(false), "record {k}");
    }
}

/// A flipped bit anywhere in a record — header, ciphertext, tag — fails it with
/// bad_record_mac (or a header error), and nothing of its end is handed up: no last byte, no
/// close, and every later step fails too.
#[test]
fn a_flipped_bit_fails_the_record() {
    let s = secret("a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebfc0");
    let (wire, want, ends) = three_records(&s);
    let starts = [0, ends[0], ends[1], ends[2]];
    let k_of = |p: usize| starts.iter().rposition(|&a| a <= p).unwrap();
    let mut positions = Vec::new();
    for k in 0..4 {
        let (a, b) = (starts[k], ends[k]);
        // the header's length bytes, the first and last ciphertext bytes, the tag
        positions.extend([
            a + 1,
            a + 3,
            a + 4,
            a + 5,
            a + 6,
            b - 17,
            b - 16,
            b - 9,
            b - 1,
        ]);
        positions.extend((a + 5..b - 16).step_by(331));
    }
    for &p in &positions {
        for bit in [0u8, 3, 7] {
            let mut bad = wire.clone();
            bad[p] ^= 1 << bit;
            for piece in [1usize, 7, 1460] {
                let (got, end, mut r) = read_all(&s, &bad, &mut || piece);
                let header = p - starts[k_of(p)] < 5;
                // (a changed length moves where the tag is looked for: a wrong tag there, or
                // the bytes end inside the longer record)
                assert!(
                    matches!(end, Err(Error::BadRecordMac))
                        || header
                            && matches!(end, Err(Error::Header | Error::Length | Error::Truncated)),
                    "byte {p} bit {bit} pieces {piece}: {end:?}"
                );
                // the records before the bad one, whole; of the bad one never its last two
                // plaintext bytes (the last data byte and the type, as far as the reader can
                // tell), and nothing of a short one
                let k = k_of(p);
                let data_ends = [0, 5, 3005, 5008];
                let inner = [6, 3041, 2004, 2];
                let lo = data_ends[k];
                assert_eq!(&got[..lo], &want[..lo], "byte {p} bit {bit} pieces {piece}");
                if !header {
                    let hi = if k == 1 || k == 2 {
                        lo + inner[k] - 2
                    } else {
                        lo
                    };
                    assert!(
                        got.len() <= hi,
                        "byte {p} bit {bit} pieces {piece}: {} bytes handed up",
                        got.len()
                    );
                }
                let e = end.unwrap_err();
                assert_eq!(r.step(&mut [0u8; 8]), Err(e));
                assert_eq!(r.end(), Err(e));
            }
        }
    }
}

/// A connection that ends inside a record — in its header, its data or its tag — is
/// truncated, not closed; between records it ends cleanly.
#[test]
fn a_truncated_record_is_an_error() {
    let s = secret("1111111111111111111111111111111111111111111111111111111111111111");
    let (wire, _, ends) = three_records(&s);
    for cut in 1..ends[2] {
        let (_, end, _) = read_all(&s, &wire[..cut], &mut || 512);
        if ends.contains(&cut) {
            assert_eq!(end, Ok(false), "cut at {cut}");
        } else {
            assert_eq!(end, Err(Error::Truncated), "cut at {cut}");
        }
    }
}
