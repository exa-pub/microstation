use std::cell::RefCell;
use std::rc::Rc;

use rgb_panel::{
    init, sequence_len, timing, write_sequence, Cmd, Controller, Lines, Panel, RgbPanel, COLMOD_16,
    COLMOD_18, GC9503_MADCTL_DEFAULT,
};
use testkit::{block_on, CountDelay};

/// Every `set` call: (cs, scl, sda); the second field fails the n-th call.
type Calls = (Vec<(bool, bool, bool)>, Option<usize>);
#[derive(Clone, Default)]
struct Rec(Rc<RefCell<Calls>>);
impl Lines for Rec {
    type Error = ();
    async fn set(&mut self, cs: bool, scl: bool, sda: bool) -> Result<(), ()> {
        let mut s = self.0.borrow_mut();
        if s.1 == Some(s.0.len()) {
            return Err(());
        }
        s.0.push((cs, scl, sda));
        Ok(())
    }
}

/// What a 3-wire receiver takes: on each rising clock edge with CS low one bit; nine bits a
/// word; CS high ends a command (a partial word is dropped). Returns (command, parameters).
fn decode(calls: &[(bool, bool, bool)]) -> Vec<(u8, Vec<u8>)> {
    let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
    let (mut scl, mut cs) = (false, true);
    let (mut word, mut n) = (0u16, 0);
    for &(c, k, d) in calls {
        if c && !cs {
            n = 0;
            word = 0;
        }
        if !c && k && !scl {
            word = word << 1 | d as u16;
            n += 1;
            if n == 9 {
                let b = word as u8;
                if word & 0x100 == 0 {
                    out.push((b, vec![]));
                } else {
                    out.last_mut().expect("data before a command").1.push(b);
                }
                n = 0;
                word = 0;
            }
        }
        // the data line never changes while the clock is high
        if k && scl {
            panic!("two rising edges without a falling one");
        }
        scl = k;
        cs = c;
    }
    out
}

fn seq(table: &'static [Cmd], p: Panel) -> Vec<Cmd> {
    let p: &'static Panel = Box::leak(Box::new(p));
    let mut v = vec![Cmd::new(0, &[]); sequence_len(p.controller, table)];
    assert_eq!(write_sequence(table, p, &mut v), v.len());
    v
}

#[test]
fn a_command_is_nine_bit_words_in_one_chip_select() {
    let r = Rec::default();
    let mut p = RgbPanel::new(r.clone());
    block_on(p.command(0x3A, &[0x55])).unwrap();
    let calls = r.0.borrow().0.clone();
    // two edges a bit, eighteen bits, then CS high with the clock low
    assert_eq!(calls.len(), 2 * 18 + 1);
    assert_eq!(calls.last(), Some(&(true, false, false)));
    assert!(calls[..36].iter().all(|c| !c.0), "CS low throughout");
    // D/C 0, then 3Ah MSB first; D/C 1, then 55h
    let bits: Vec<bool> = calls[..36]
        .chunks(2)
        .map(|e| {
            assert_eq!(
                (e[0].1, e[1].1, e[0].2),
                (false, true, e[1].2),
                "set low, taken high"
            );
            e[1].2
        })
        .collect();
    let want: Vec<bool> = [0x03Au16, 0x155]
        .iter()
        .flat_map(|w| (0..9).rev().map(move |i| w >> i & 1 != 0))
        .collect();
    assert_eq!(bits, want);
    assert_eq!(decode(&calls), vec![(0x3A, vec![0x55])]);
}

#[test]
fn st7701s_sequence_leaves_command2_then_madctl_colmod_then_the_table() {
    let panel = Panel {
        controller: Controller::St7701s,
        madctl: 0,
        colmod: COLMOD_18,
        timing: timing::RGB_480X480,
    };
    let s = seq(init::ST7701S_WAVESHARE_4B, panel);
    assert_eq!(s.len(), init::ST7701S_WAVESHARE_4B.len() + 3);
    let r = Rec::default();
    let d = CountDelay::default();
    block_on(RgbPanel::new(r.clone()).init(&s, &mut d.clone())).unwrap();
    let got = decode(&r.0.borrow().0);
    assert_eq!(
        got[..3],
        [
            (0xFF, vec![0x77, 0x01, 0, 0, 0]),
            (0x36, vec![0x00]),
            (0x3A, vec![0x60])
        ]
    );
    assert_eq!(got.len(), s.len());
    for (g, c) in got.iter().zip(&s) {
        assert_eq!((g.0, g.1.as_slice()), (c.cmd, c.data));
    }
    // SLPOUT 120 ms first, C2h 20 ms, INVON 120 ms
    assert_eq!(d.total_ms(), 260);
    assert_eq!(got.last().unwrap().0, 0x29);
}

#[test]
fn gc9503_sequence_starts_with_its_vendor_madctl() {
    let panel = Panel {
        controller: Controller::Gc9503,
        madctl: GC9503_MADCTL_DEFAULT,
        colmod: COLMOD_16,
        timing: timing::RGB_480X480,
    };
    let s = seq(init::GC9503, panel);
    assert_eq!((s[0].cmd, s[0].data), (0xB1, &[0x10][..]));
    assert_eq!((s[1].cmd, s[1].data), (0x3A, &[0x50][..]));
    assert_eq!(s[2].data, &[0x55, 0xAA, 0x52, 0x08, 0x00], "the F0h unlock");
    assert_eq!(s.iter().map(|c| c.ms as u32).sum::<u32>(), 140);
    // the ST7262 takes nothing
    let st = Panel {
        controller: Controller::St7262,
        madctl: 0,
        colmod: 0,
        timing: timing::ST7262_WAVESHARE_7C,
    };
    assert!(seq(&[], st).is_empty());
}

#[test]
fn an_error_still_raises_chip_select() {
    let r = Rec::default();
    r.0.borrow_mut().1 = Some(5);
    let mut p = RgbPanel::new(r.clone());
    assert_eq!(block_on(p.command(0x11, &[])), Err(()));
    r.0.borrow_mut().1 = None;
    block_on(p.idle()).unwrap();
    assert_eq!(r.0.borrow().0.last(), Some(&(true, false, false)));
}

#[test]
fn tables_hold_what_their_sources_end_with() {
    for (name, t) in [
        ("st7701s", init::ST7701S),
        ("4b", init::ST7701S_WAVESHARE_4B),
        ("gc9503", init::GC9503),
        ("yuying", init::GC9503_YUYING_376X960),
    ] {
        let cmds: Vec<u8> = t.iter().map(|c| c.cmd).collect();
        assert!(
            cmds.contains(&0x11) && *cmds.last().unwrap() == 0x29,
            "{name}"
        );
        assert!(t.iter().all(|c| c.data.len() <= 52), "{name}");
    }
    assert_eq!(init::ST7701S.len(), 35);
    assert_eq!(init::GC9503.len(), 43);
    assert_eq!(init::GC9503_YUYING_376X960.len(), 36);
}

#[test]
fn timings_give_rate_size_and_bandwidth() {
    let t = timing::RGB_480X480;
    assert_eq!((t.h_total(), t.v_total()), (520, 510));
    assert_eq!(t.refresh_mhz(), 60_331);
    assert_eq!((t.h_blank_front(), t.v_blank_front()), (20, 20));
    assert_eq!(t.frame_bytes(), 460_800);
    assert_eq!(t.peak_read_bytes_per_s(), 32_000_000);
    assert_eq!(timing::ST7262_EV_BOARD_2.refresh_mhz(), 35_395);
    assert_eq!(timing::ST7262_WAVESHARE_4_3C.refresh_mhz(), 39_531);
    assert_eq!(timing::RGB_376X960.refresh_mhz(), 36_036);
    assert_eq!(timing::ST7262_WAVESHARE_7C.frame_bytes(), 768_000);
}
