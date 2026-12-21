use alloc::{vec, vec::Vec};

use crate::{
    frame::{self, Frames, HEADER, Iface, MORE_FRAGMENT, PRIV_EVENT},
    init,
    pb::{Reader, Value, Writer},
    rpc::{self, Event, InitConfig, Request, StaConfig, id},
    serial::{self, Endpoint, Reassembly},
};

/// A frame as a slave sends it: header, payload, checksum.
fn slave_frame(iface: u8, flags: u8, pkt_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut b = alloc::vec![0u8; HEADER];
    b.extend_from_slice(payload);
    b[0] = iface;
    b[1] = flags;
    b[2..4].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    b[4..6].copy_from_slice(&12u16.to_le_bytes());
    b[11] = pkt_type;
    let sum = frame::checksum(&b);
    b[6..8].copy_from_slice(&sum.to_le_bytes());
    b
}

#[test]
fn a_sealed_frame_parses_with_its_checksum() {
    let mut buf = [0u8; 64];
    buf[HEADER..HEADER + 5].copy_from_slice(b"hello");
    frame::seal(&mut buf, Iface::Sta, 0, 5, 7, 0);
    assert_eq!(&buf[..12], &[1, 0, 5, 0, 12, 0, 0x2d, 0x02, 7, 0, 0, 0]);
    let f = frame::parse(&buf[..17], true).unwrap();
    assert_eq!(f.iface, Iface::Sta as u8);
    assert_eq!(f.seq, 7);
    assert_eq!(&buf[f.payload.clone()], b"hello");
    assert_eq!(f.len(), 17);
    buf[13] ^= 1;
    assert_eq!(frame::parse(&buf[..17], true), Err(frame::Error::Checksum));
    // (a slave without checksums sends zero there)
    assert!(frame::parse(&buf[..17], false).is_ok());
}

#[test]
fn malformed_frames_are_refused() {
    let mut f = slave_frame(1, 0, 0, b"abc");
    assert_eq!(frame::parse(&f[..10], false), Err(frame::Error::Short));
    assert_eq!(frame::parse(&f[..14], false), Err(frame::Error::Short));
    f[4] = 16;
    assert_eq!(frame::parse(&f, false), Err(frame::Error::Offset));
    let empty = slave_frame(1, 0, 0, b"");
    assert_eq!(frame::parse(&empty, false), Err(frame::Error::Length));
}

#[test]
fn a_stream_splits_into_its_frames_and_keeps_a_cut_one() {
    let mut s = slave_frame(1, 0, 0, &[0xaa; 60]);
    s.extend(slave_frame(3, 0, 0, b"rpc"));
    let third = slave_frame(1, 0, 0, &[0xbb; 100]);
    s.extend_from_slice(&third[..40]);
    let mut it = Frames::new(&s, true, false);
    let a = it.next().unwrap().unwrap();
    let b = it.next().unwrap().unwrap();
    assert_eq!((a.iface, a.payload.clone()), (1, 12..72));
    assert_eq!((b.iface, &s[b.payload.clone()]), (3, &b"rpc"[..]));
    assert_eq!(it.next(), Some(Err(frame::Error::Short)));
    assert_eq!(it.next(), None);
    // the cut frame's bytes start here: the next read completes them
    assert_eq!(it.rest(), 72 + 15);
}

#[test]
fn an_aggregate_of_a_3_0_slave_is_padded_and_terminated() {
    // two frames of 22 and 13 payload bytes, each padded to 4, then a header of length 0
    let mut s = slave_frame(3, 0, 0, &[1; 22]);
    s.extend_from_slice(&[0, 0]);
    s.extend(slave_frame(1, 0, 0, &[2; 13]));
    s.extend_from_slice(&[0, 0, 0]);
    s.extend_from_slice(&[0; 16]);
    let mut it = Frames::new(&s, true, true);
    let a = it.next().unwrap().unwrap();
    let b = it.next().unwrap().unwrap();
    assert_eq!((a.payload.clone(), b.payload.clone()), (12..34, 48..61));
    assert_eq!(it.next(), None);
    assert_eq!(it.rest(), s.len());
    // the padding of the last frame ends the read
    let one = [slave_frame(3, 0, 0, &[1; 22]), vec![0, 0]].concat();
    let mut it = Frames::new(&one, true, true);
    assert!(it.next().unwrap().is_ok());
    assert_eq!((it.next(), it.rest()), (None, 36));
    // the 3.0 slave's start-up tags its buffer configuration: aggregated when slave-to-host
    // is SW_AGGR (0)
    let ev = [init::EVENT_INIT, 7, 0x1b, 5, 0, 0, 0x1f, 0, 0x1f];
    assert!(init::parse_init(&ev).unwrap().aggregated);
    assert!(!init::parse_init(&init_2_13()).unwrap().aggregated);
}

/// The start-up event of a 2.13 slave on a C6 (sdio_slave_api.c's order and values).
fn init_2_13() -> Vec<u8> {
    let tlvs = [
        0x12, 1, 0x0d, // chip
        0x18, 1, 1, // streaming
        0x11, 1, 0x05, // WLAN + BT over SDIO
        0x16, 4, 0x10, 0, 0, 0, // ext caps
        0x13, 1, 0, // raw tp
        0x15, 1, 20, // tx queue
        0x14, 1, 0, // rx queue
        0x17, 4, 1, 13, 2, 0, // 2.13.1
        0x1c, 4, 0x00, 0x06, 0, 0, // 1536
    ];
    let mut p = alloc::vec![init::EVENT_INIT, tlvs.len() as u8];
    p.extend_from_slice(&tlvs);
    p
}

#[test]
fn the_slaves_start_up_event_is_read_in_every_version() {
    let s = init::parse_init(&init_2_13()).unwrap();
    assert_eq!(s.chip, Some(init::CHIP_C6));
    assert_eq!(s.version, Some((2, 13, 1)));
    assert_eq!(s.streaming, Some(true));
    assert_eq!(s.tx_queue, Some(20));
    assert_eq!(s.transfer_size, Some(1536));
    assert!(!s.checksums());
    // 1.4: chip, caps, raw tp, rx queue; no version, no mode
    let old = [
        init::EVENT_INIT,
        12,
        0x12,
        1,
        0x0d,
        0x11,
        1,
        0x85,
        0x13,
        1,
        0,
        0x14,
        1,
        0,
    ];
    let s = init::parse_init(&old).unwrap();
    assert_eq!((s.chip, s.version, s.streaming), (Some(0x0d), None, None));
    assert!(s.checksums());
    // 3.0: its negotiation tags (header V2, RPC V3, endpoints, feature caps) are skipped
    let mut new = alloc::vec![init::EVENT_INIT, 0];
    new.extend_from_slice(&[
        0x12, 1, 0x0d, 0x19, 8, 1, 2, 3, 4, 5, 6, 7, 8, 0x20, 1, 2, 0x22, 1, 3,
    ]);
    new.extend_from_slice(&[0x24, 6]);
    new.extend_from_slice(b"RPCReq");
    new.extend_from_slice(&[0x17, 4, 10, 0, 3, 0]);
    new[1] = (new.len() - 2) as u8;
    let s = init::parse_init(&new).unwrap();
    assert_eq!((s.chip, s.version), (Some(0x0d), Some((3, 0, 10))));
    assert_eq!(init::parse_init(&[0x33, 0]), Err(init::Error::NotInit));
}

#[test]
fn the_host_answers_with_its_configuration() {
    let s = init::parse_init(&init_2_13()).unwrap();
    let c = init::host_config(&s);
    assert_eq!(c[0], init::EVENT_INIT);
    assert_eq!(usize::from(c[1]), c.len() - 2);
    // (tag, value) pairs: no capabilities, the chip acknowledged, no test, no throttling
    let pairs: Vec<(u8, u8)> = c[2..].chunks(3).map(|t| (t[0], t[2])).collect();
    assert_eq!(
        pairs,
        [(0x44, 0), (0x45, 0x0d), (0x46, 0), (0x47, 0), (0x48, 0)]
    );
}

#[test]
fn a_request_goes_to_the_response_endpoint() {
    let mut out = alloc::vec![0u8; serial::REQUEST_HEAD];
    out.extend_from_slice(b"\x08\x01");
    serial::request_head(&mut out, 2);
    assert_eq!(
        &out[..serial::REQUEST_HEAD],
        b"\x01\x06\x00RPCRsp\x02\x02\x00"
    );
    let (ep, data) = serial::parse(&out).unwrap();
    assert_eq!((ep, data), (Endpoint::Response, &b"\x08\x01"[..]));
    let evt = b"\x01\x06\x00RPCEvt\x02\x01\x00\x2a";
    assert_eq!(serial::parse(evt), Ok((Endpoint::Event, &b"\x2a"[..])));
    assert_eq!(
        serial::parse(b"\x01\x03\x00abc\x02\x00\x00"),
        Err(serial::Error::Endpoint)
    );
    assert_eq!(
        serial::parse(b"\x01\x09\x00RPC"),
        Err(serial::Error::Malformed)
    );
}

#[test]
fn fragments_join_into_one_message() {
    let mut r = Reassembly::new();
    assert_eq!(r.push(MORE_FRAGMENT, b"abc"), Ok(None));
    assert_eq!(r.push(MORE_FRAGMENT, b"def"), Ok(None));
    assert_eq!(r.push(0, b"g"), Ok(Some(&b"abcdefg"[..])));
    assert_eq!(r.push(0, b"next"), Ok(Some(&b"next"[..])));
    // too long: refused once, its remaining fragments dropped, the next message whole
    let big = [0u8; 1500];
    for _ in 0..5 {
        assert_eq!(r.push(MORE_FRAGMENT, &big), Ok(None));
    }
    assert_eq!(r.push(MORE_FRAGMENT, &big), Err(serial::Error::TooLong));
    assert_eq!(r.push(MORE_FRAGMENT, &big), Ok(None));
    assert_eq!(r.push(0, &big), Ok(None));
    assert_eq!(r.push(0, b"ok"), Ok(Some(&b"ok"[..])));
}

#[test]
fn protobuf_varints_and_nested_messages() {
    let mut v = Vec::new();
    let mut w = Writer(&mut v);
    w.uint(1, 300);
    w.int(2, -1);
    w.uint(3, 0); // left out
    w.msg(4, |w| w.bytes(1, &[7; 200]));
    assert_eq!(&v[..3], &[0x08, 0xac, 0x02]);
    assert_eq!(&v[3..5], &[0x10, 0xff]);
    assert_eq!(v[13], 0x01); // the tenth byte of -1
    // field 4: two-byte length 203
    assert_eq!(&v[14..17], &[0x22, 0xcb, 0x01]);
    let f: Vec<_> = Reader(&v).map(Result::unwrap).collect();
    assert_eq!(f[0], (1, Value::Varint(300)));
    assert_eq!(f[1].1.int(), -1);
    assert_eq!(f[2].0, 4);
    let inner: Vec<_> = Reader(f[2].1.bytes()).map(Result::unwrap).collect();
    assert_eq!(inner, [(1, Value::Bytes(&[7; 200]))]);
    assert!(Reader(&[0x0a, 0x05, 1]).next().unwrap().is_err());
}

#[test]
fn requests_encode_as_protobuf_c_expects() {
    let mut out = Vec::new();
    Request::GetMac.encode(5, &mut out);
    // msg_type 1, msg_id 257, uid 5, an empty req_get_mac_address (field 257)
    assert_eq!(
        out,
        [0x08, 0x01, 0x10, 0x81, 0x02, 0x18, 0x05, 0x8a, 0x10, 0x00]
    );

    let cfg = StaConfig {
        ssid: b"M5EMU",
        password: b"secret",
        bssid: Some([1, 2, 3, 4, 5, 6]),
        channel: 6,
        all_channels: true,
    };
    let mut out = Vec::new();
    Request::SetConfig(&cfg).encode(9, &mut out);
    let m = rpc::decode(&out).unwrap();
    assert_eq!((m.kind, m.id, m.uid), (rpc::REQUEST, id::SET_CONFIG, 9));
    let wifi_config = Reader(m.body)
        .find(|f| f.unwrap().0 == 2)
        .unwrap()
        .unwrap()
        .1;
    let sta = Reader(wifi_config.bytes()).next().unwrap().unwrap();
    assert_eq!(sta.0, 2);
    let f: Vec<_> = Reader(sta.1.bytes()).map(Result::unwrap).collect();
    assert_eq!(f[0], (1, Value::Bytes(b"M5EMU")));
    assert_eq!(f[1], (2, Value::Bytes(b"secret")));
    assert_eq!(f[2], (3, Value::Varint(1)));
    assert_eq!(f[3], (4, Value::Varint(1)));
    assert_eq!(f[4], (5, Value::Bytes(&[1, 2, 3, 4, 5, 6])));
    assert_eq!(f[5], (6, Value::Varint(6)));
    // the threshold and the PMF settings are always there (a 1.4 slave reads both blindly)
    assert_eq!(f[6], (9, Value::Bytes(&[])));
    assert_eq!(f[7].0, 10);

    let mut out = Vec::new();
    Request::WifiInit(&InitConfig::C6).encode(1, &mut out);
    let m = rpc::decode(&out).unwrap();
    let cfg = Reader(m.body).next().unwrap().unwrap().1.bytes();
    let magic = Reader(cfg).map(Result::unwrap).find(|f| f.0 == 20).unwrap();
    assert_eq!(magic.1.int(), 0x1F2F_3F4F);
}

/// An `Rpc` as the slave's protobuf-c writes it.
fn slave_rpc(kind: u32, id: u32, uid: u32, body: impl FnOnce(&mut Writer<'_>)) -> Vec<u8> {
    let mut v = Vec::new();
    let mut w = Writer(&mut v);
    w.uint(1, u64::from(kind));
    w.uint(2, u64::from(id));
    w.uint(3, u64::from(uid));
    w.msg(id, body);
    v
}

#[test]
fn responses_carry_their_status_and_values() {
    let r = slave_rpc(rpc::RESPONSE, id::response(id::GET_MAC), 5, |w| {
        w.bytes(1, &[0x40, 0x4c, 0xca, 1, 2, 3]);
        w.int(2, 0);
    });
    let m = rpc::decode(&r).unwrap();
    assert_eq!((m.kind, m.uid, m.status()), (rpc::RESPONSE, 5, Ok(0)));
    assert_eq!(m.mac(), Ok([0x40, 0x4c, 0xca, 1, 2, 3]));

    let r = slave_rpc(rpc::RESPONSE, id::response(id::CONNECT), 6, |w| {
        w.int(1, 0x3001)
    });
    assert_eq!(rpc::decode(&r).unwrap().status(), Ok(0x3001));

    let r = slave_rpc(rpc::RESPONSE, id::response(id::FW_VERSION), 7, |w| {
        w.uint(2, 2);
        w.uint(3, 13);
        w.uint(4, 1);
    });
    assert_eq!(rpc::decode(&r).unwrap().fw_version(), Ok((2, 13, 1)));

    let r = slave_rpc(rpc::RESPONSE, id::response(id::SCAN_AP_RECORDS), 8, |w| {
        w.uint(2, 2);
        for (ssid, rssi, ch) in [(&b"M5EMU\0\0\0"[..], -40, 6u64), (&b"other"[..], -71, 11)] {
            w.msg(3, |w| {
                w.bytes(1, &[9, 8, 7, 6, 5, 4]);
                w.bytes(2, ssid);
                w.uint(3, ch);
                w.int(5, rssi);
                w.uint(6, 3);
            });
        }
    });
    let m = rpc::decode(&r).unwrap();
    let aps: Vec<_> = m.ap_records().map(Result::unwrap).collect();
    assert_eq!(aps.len(), 2);
    assert_eq!(
        (aps[0].ssid, aps[0].rssi, aps[0].channel),
        (&b"M5EMU"[..], -40, 6)
    );
    assert_eq!(
        (aps[1].ssid, aps[1].authmode, aps[1].bssid[0]),
        (&b"other"[..], 3, 9)
    );
}

#[test]
fn events_are_told_apart() {
    let e = slave_rpc(rpc::EVENT, id::EVENT_STA_CONNECTED, 0, |w| {
        w.int(1, 0);
        w.msg(2, |w| {
            w.bytes(
                1,
                b"M5EMU\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
            );
            w.uint(2, 5);
            w.bytes(3, &[1, 2, 3, 4, 5, 6]);
            w.uint(4, 6);
            w.uint(5, 3);
        })
    });
    let m = rpc::decode(&e).unwrap();
    assert_eq!(m.kind, rpc::EVENT);
    assert_eq!(
        m.event(),
        Ok(Event::StaConnected {
            ssid: b"M5EMU",
            bssid: [1, 2, 3, 4, 5, 6],
            channel: 6,
            authmode: 3
        })
    );
    let e = slave_rpc(rpc::EVENT, id::EVENT_STA_DISCONNECTED, 0, |w| {
        w.msg(2, |w| {
            w.bytes(1, b"M5EMU");
            w.uint(2, 5);
            w.uint(4, 15);
            w.int(5, -60);
        })
    });
    match rpc::decode(&e).unwrap().event().unwrap() {
        Event::StaDisconnected { reason, rssi, .. } => assert_eq!((reason, rssi), (15, -60)),
        other => panic!("{other:?}"),
    }
    let e = slave_rpc(rpc::EVENT, id::EVENT_SCAN_DONE, 0, |w| {
        w.msg(2, |w| w.uint(2, 4))
    });
    assert_eq!(
        rpc::decode(&e).unwrap().event(),
        Ok(Event::ScanDone {
            status: 0,
            number: 4
        })
    );
    let e = slave_rpc(rpc::EVENT, id::EVENT_NO_ARGS, 0, |w| {
        w.int(2, rpc::WIFI_EVENT_STA_START)
    });
    assert_eq!(rpc::decode(&e).unwrap().event(), Ok(Event::NoArgs(2)));
    let e = slave_rpc(rpc::EVENT, id::EVENT_INIT, 0, |w| w.bytes(1, &[1]));
    assert_eq!(rpc::decode(&e).unwrap().event(), Ok(Event::Init));
}

/// The start-up as a host runs it against a scripted slave: its event in a PRIV frame, the
/// host's answer, a request and its response through SERIAL with the endpoint TLVs.
#[test]
fn a_scripted_slave_starts_and_answers() {
    // slave -> host: the start-up event
    let wire = slave_frame(Iface::Priv as u8, 0, PRIV_EVENT, &init_2_13());
    let f = frame::parse(&wire, false).unwrap();
    assert_eq!((f.iface, f.pkt_type), (Iface::Priv as u8, PRIV_EVENT));
    let slave = init::parse_init(&wire[f.payload]).unwrap();
    // host -> slave: the configuration
    let cfg = init::host_config(&slave);
    let mut out = alloc::vec![0u8; HEADER + cfg.len()];
    out[HEADER..].copy_from_slice(&cfg);
    frame::seal(&mut out, Iface::Priv, 0, cfg.len(), 0, PRIV_EVENT);
    assert_eq!(frame::parse(&out, true).unwrap().pkt_type, PRIV_EVENT);
    // host -> slave: a request in one buffer, header, TLVs and message
    let mut req = alloc::vec![0u8; HEADER + serial::REQUEST_HEAD];
    Request::FwVersion.encode(42, &mut req);
    let n = req.len() - HEADER - serial::REQUEST_HEAD;
    serial::request_head(&mut req[HEADER..], n);
    let len = req.len() - HEADER;
    frame::seal(&mut req, Iface::Serial, 0, len, 1, 0);
    let f = frame::parse(&req, true).unwrap();
    let (ep, data) = serial::parse(&req[f.payload]).unwrap();
    assert_eq!(ep, Endpoint::Response);
    let m = rpc::decode(data).unwrap();
    assert_eq!((m.id, m.uid), (id::FW_VERSION, 42));
    // slave -> host: the response in two fragments
    let body = slave_rpc(rpc::RESPONSE, id::response(id::FW_VERSION), 42, |w| {
        w.uint(2, 2)
    });
    let mut msg = b"\x01\x06\x00RPCRsp\x02".to_vec();
    msg.extend_from_slice(&(body.len() as u16).to_le_bytes());
    msg.extend_from_slice(&body);
    let (a, b) = msg.split_at(7);
    let mut stream = slave_frame(Iface::Serial as u8, MORE_FRAGMENT, 0, a);
    stream.extend(slave_frame(Iface::Serial as u8, 0, 0, b));
    let mut r = Reassembly::new();
    let mut got = None;
    for f in Frames::new(&stream, true, false) {
        let f = f.unwrap();
        if let Some(m) = r.push(f.flags, &stream[f.payload]).unwrap() {
            got = Some(m.to_vec());
        }
    }
    let got = got.unwrap();
    let (ep, data) = serial::parse(&got).unwrap();
    assert_eq!(ep, Endpoint::Response);
    let m = rpc::decode(data).unwrap();
    assert_eq!(
        (m.id, m.uid, m.fw_version()),
        (id::response(id::FW_VERSION), 42, Ok((2, 0, 0)))
    );
}
