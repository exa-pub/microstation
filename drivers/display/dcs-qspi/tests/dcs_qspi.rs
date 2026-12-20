//! The bytes on the bus, per access, from a recording QSPI bus.
use dcs_qspi::{chip, cmd, init, op, sequence, sequence_len, Cmd, DcsQspi, Error, Panel, QspiBus};
use std::cell::RefCell;
use std::rc::Rc;
use testkit::{block_on, BusFault, CountDelay};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ev {
    Write(u8, u8, Vec<u8>),
    Read(u8, u8, usize),
    BeginQuad(u8, u8),
    Quad(Vec<u8>),
    End,
}

#[derive(Clone, Default)]
struct Rec {
    log: Rc<RefCell<Vec<Ev>>>,
    answer: Rc<RefCell<Vec<u8>>>,
    fail_quad: Rc<RefCell<bool>>,
}

impl Rec {
    fn take(&self) -> Vec<Ev> {
        std::mem::take(&mut self.log.borrow_mut())
    }
}

impl QspiBus for Rec {
    type Error = BusFault;
    async fn write(&mut self, opcode: u8, cmd: u8, data: &[u8]) -> Result<(), BusFault> {
        self.log
            .borrow_mut()
            .push(Ev::Write(opcode, cmd, data.to_vec()));
        Ok(())
    }
    async fn read(&mut self, opcode: u8, cmd: u8, buf: &mut [u8]) -> Result<(), BusFault> {
        self.log.borrow_mut().push(Ev::Read(opcode, cmd, buf.len()));
        buf.copy_from_slice(&self.answer.borrow()[..buf.len()]);
        Ok(())
    }
    async fn begin_quad(&mut self, opcode: u8, cmd: u8) -> Result<(), BusFault> {
        self.log.borrow_mut().push(Ev::BeginQuad(opcode, cmd));
        Ok(())
    }
    async fn write_quad(&mut self, data: &[u8]) -> Result<(), BusFault> {
        if *self.fail_quad.borrow() {
            return Err(BusFault);
        }
        self.log.borrow_mut().push(Ev::Quad(data.to_vec()));
        Ok(())
    }
    async fn end(&mut self) -> Result<(), BusFault> {
        self.log.borrow_mut().push(Ev::End);
        Ok(())
    }
}

static ROUND: Panel = Panel {
    width: 466,
    height: 466,
    x_offset: 6,
    y_offset: 0,
    madctl: 0,
    invert: false,
};

fn w(c: u8, d: &[u8]) -> Ev {
    Ev::Write(op::WRITE, c, d.to_vec())
}

#[test]
fn the_sequence_is_the_table_then_colmod_madctl_and_inversion() {
    static P: Panel = Panel {
        width: 360,
        height: 360,
        x_offset: 0,
        y_offset: 0,
        madctl: 0xC0,
        invert: true,
    };
    const N: usize = sequence_len(init::ST77916_V2);
    static SEQ: [Cmd; N] = sequence(&chip::ST77916, init::ST77916_V2, &P);
    assert_eq!(&SEQ[..N - 3], init::ST77916_V2);
    assert_eq!(
        SEQ[N - 3..]
            .iter()
            .map(|c| (c.cmd, c.data))
            .collect::<Vec<_>>(),
        [
            (cmd::COLMOD, &[0x55][..]),
            (cmd::MADCTL, &[0xC0]),
            (cmd::INVON, &[])
        ]
    );
    // the ST77922's own pixel format
    static SEQ22: [Cmd; sequence_len(init::ST77922)] = sequence(&chip::ST77922, init::ST77922, &P);
    assert_eq!(SEQ22[SEQ22.len() - 3].data, &[0x01]);

    let bus = Rec::default();
    let mut d = DcsQspi::new(bus.clone(), &chip::ST77916, &P);
    let delay = CountDelay::default();
    block_on(d.init(&SEQ, &mut delay.clone())).unwrap();
    let log = bus.take();
    assert_eq!(log.len(), N);
    assert!(log.iter().all(|e| matches!(e, Ev::Write(op::WRITE, _, _))));
    assert_eq!(log[0], w(0xF0, &[0x28]));
    let waits: u64 = SEQ.iter().map(|c| c.ms as u64).sum();
    assert_eq!(delay.total_ms(), waits);
}

/// Every table wakes the controller and leaves DISPON and MADCTL (user page) to the driver.
#[test]
fn tables_wake_and_leave_dispon_and_madctl_out() {
    for (name, t, pages) in [
        ("ST77916", init::ST77916, None),
        ("ST77916_V1", init::ST77916_V1, None),
        ("ST77916_V2", init::ST77916_V2, None),
        ("ST77916_TAIJI", init::ST77916_TAIJI, None),
        ("CO5300", init::CO5300, Some(0xFE)),
        ("CO5300_175", init::CO5300_175, Some(0xFE)),
        ("CO5300_132", init::CO5300_132, Some(0xFE)),
        ("CO5300_206", init::CO5300_206, Some(0xFE)),
        ("SH8601", init::SH8601, Some(0xFE)),
        ("SPD2010", init::SPD2010, Some(0xFF)),
        ("AXS15231B_349", init::AXS15231B_349, None),
        ("AXS15231B_35B", init::AXS15231B_35B, None),
        ("ST77922", init::ST77922, None),
    ] {
        let mut user = true;
        let mut woke = false;
        for c in t {
            match (pages, c.cmd) {
                (Some(0xFE), 0xFE) => user = c.data == [0],
                (Some(0xFF), 0xFF) if c.data.len() == 3 => user = c.data[2] == 0,
                _ => {}
            }
            if user {
                assert!(
                    c.cmd != cmd::DISPON && c.cmd != cmd::MADCTL,
                    "{name}: {:02X}",
                    c.cmd
                );
                woke |= c.cmd == cmd::SLPOUT && c.ms >= 100;
            }
        }
        assert!(woke, "{name} wakes");
        assert!(user, "{name} ends on the user page");
    }
}

#[test]
fn pixels_go_after_caset_raset_on_four_lines_in_one_select() {
    let bus = Rec::default();
    let mut d = DcsQspi::new(bus.clone(), &chip::CO5300, &ROUND);
    block_on(d.write_pixels(10, 2, 4, 2, [&[1u8; 8][..], &[2u8; 8][..]])).unwrap();
    assert_eq!(
        bus.take(),
        [
            w(cmd::CASET, &[0, 16, 0, 19]),
            w(cmd::RASET, &[0, 2, 0, 3]),
            Ev::BeginQuad(op::PIXELS, cmd::RAMWR),
            Ev::Quad(vec![1; 8]),
            Ev::Quad(vec![2; 8]),
            Ev::End,
        ]
    );
}

#[test]
fn amoled_windows_are_even_in_ram_addresses() {
    let bus = Rec::default();
    let mut d = DcsQspi::new(bus.clone(), &chip::CO5300, &ROUND);
    // odd start, odd size
    for (x, y, wd, h) in [(1, 0, 2, 2), (0, 1, 2, 2), (0, 0, 3, 2), (0, 0, 2, 1)] {
        assert_eq!(block_on(d.begin_pixels(x, y, wd, h)), Err(Error::Window));
    }
    assert!(bus.take().is_empty(), "nothing sent for a refused window");
    assert_eq!(d.align(1, 3, 2, 2), (0, 2, 4, 4));
    assert_eq!(d.align(465, 465, 1, 1), (464, 464, 2, 2));
}

#[test]
fn spd2010_columns_in_fours() {
    static P: Panel = Panel {
        width: 412,
        height: 412,
        x_offset: 0,
        y_offset: 0,
        madctl: 0,
        invert: false,
    };
    let mut d = DcsQspi::new(Rec::default(), &chip::SPD2010, &P);
    assert_eq!(d.align(5, 7, 1, 1), (4, 7, 4, 1));
    assert_eq!(d.align(410, 0, 2, 1), (408, 0, 4, 1));
    assert_eq!(block_on(d.begin_pixels(2, 0, 4, 1)), Err(Error::Window));
    block_on(d.begin_pixels(4, 3, 8, 1)).unwrap();
}

#[test]
fn axs15231b_frames_go_as_bands_without_raset() {
    static BAR: Panel = Panel {
        width: 172,
        height: 640,
        x_offset: 0,
        y_offset: 0,
        madctl: 0,
        invert: false,
    };
    let bus = Rec::default();
    let mut d = DcsQspi::new(bus.clone(), &chip::AXS15231B, &BAR);
    assert_eq!(d.align(10, 20, 5, 5), (0, 20, 172, 5));
    // not full width, or not from row 0
    assert_eq!(block_on(d.begin_pixels(0, 0, 100, 10)), Err(Error::Window));
    assert_eq!(block_on(d.begin_pixels(0, 10, 172, 10)), Err(Error::Window));
    block_on(d.begin_pixels(0, 0, 172, 10)).unwrap();
    block_on(d.end_pixels()).unwrap();
    block_on(d.begin_pixels(0, 10, 172, 630)).unwrap();
    block_on(d.end_pixels()).unwrap();
    assert_eq!(
        bus.take(),
        [
            w(cmd::CASET, &[0, 0, 0, 171]),
            Ev::BeginQuad(op::PIXELS, cmd::RAMWR),
            Ev::End,
            w(cmd::CASET, &[0, 0, 0, 171]),
            Ev::BeginQuad(op::PIXELS, cmd::RAMWRC),
            Ev::End,
        ]
    );
    // a band that skips rows is refused; a new frame starts at row 0
    assert_eq!(block_on(d.begin_pixels(0, 0, 172, 0)), Err(Error::Window));
    assert_eq!(block_on(d.begin_pixels(0, 20, 172, 1)), Err(Error::Window));
    block_on(d.begin_pixels(0, 0, 172, 640)).unwrap();
}

#[test]
fn windows_outside_the_panel_are_refused() {
    let mut d = DcsQspi::new(Rec::default(), &chip::ST77916, &ROUND);
    assert_eq!(block_on(d.begin_pixels(460, 0, 8, 2)), Err(Error::Window));
    assert_eq!(block_on(d.begin_pixels(0, 0, 0, 2)), Err(Error::Window));
}

#[test]
fn a_failed_pixel_write_raises_cs() {
    let bus = Rec::default();
    let mut d = DcsQspi::new(bus.clone(), &chip::ST77916, &ROUND);
    block_on(d.begin_pixels(0, 0, 2, 2)).unwrap();
    *bus.fail_quad.borrow_mut() = true;
    assert_eq!(block_on(d.pixels(&[0; 8])), Err(Error::Bus(BusFault)));
    assert_eq!(bus.take().last(), Some(&Ev::End));
}

#[test]
fn reads_use_the_controllers_opcode_brightness_is_wrdisbv() {
    let bus = Rec::default();
    *bus.answer.borrow_mut() = vec![0x00, 0x02, 0x7F, 0x7F];
    let mut d = DcsQspi::new(bus.clone(), &chip::ST77916, &ROUND);
    let mut id = [0u8; 4];
    block_on(d.read(cmd::RDDID, &mut id)).unwrap();
    assert_eq!(id, [0, 2, 0x7F, 0x7F]);
    let mut a = DcsQspi::new(bus.clone(), &chip::CO5300, &ROUND);
    block_on(a.read(cmd::RDDID, &mut id)).unwrap();
    block_on(a.set_brightness(0x80)).unwrap();
    block_on(a.display_on()).unwrap();
    assert_eq!(
        bus.take(),
        [
            Ev::Read(op::FAST_READ, cmd::RDDID, 4),
            Ev::Read(op::READ, cmd::RDDID, 4),
            w(cmd::WRDISBV, &[0x80]),
            w(cmd::DISPON, &[]),
        ]
    );
}
