use dcs_spi::{cmd, init, madctl, Cmd, DcsSpi, Error, Panel};
use testkit::{block_on, BusFault, CountDelay, SpiEv, SpiRec};

/// The whole set-up of `table` behind `p`, as a board's constant would hold it.
fn seq(table: &[Cmd], p: &Panel) -> Vec<Cmd> {
    let p: &'static Panel = Box::leak(Box::new(*p));
    let mut v = vec![Cmd::new(0, &[]); dcs_spi::sequence_len(table)];
    assert_eq!(dcs_spi::write_sequence(table, p, &mut v), v.len());
    v
}

/// The Core2's panel: 320 x 240 IPS, BGR, no offsets, reset by the power-up sequence.
const CORE2: Panel = Panel {
    width: 320,
    height: 240,
    x_offset: 0,
    y_offset: 0,
    madctl: madctl::BGR,
    invert: true,
};

/// The Core2's set-up as the firmware builds it: at compile time.
const CORE2_SEQ: [Cmd; dcs_spi::sequence_len(init::ILI9342C)] =
    dcs_spi::sequence(init::ILI9342C, &CORE2);

type Lcd = DcsSpi<testkit::RecSpi, testkit::RecPin, testkit::RecPin>;

fn lcd(rec: &SpiRec, panel: Panel) -> Lcd {
    DcsSpi::new(rec.bus(), rec.cs(), rec.dc(), &panel)
}

/// The events of one command as the driver must frame it.
fn framed(c: u8, data: &[u8]) -> Vec<SpiEv> {
    let mut v = vec![
        SpiEv::Cs(false),
        SpiEv::Dc(false),
        SpiEv::Write(vec![c]),
        SpiEv::Dc(true),
    ];
    if !data.is_empty() {
        v.push(SpiEv::Write(data.to_vec()));
    }
    v.extend([SpiEv::Flush, SpiEv::Cs(true)]);
    v
}

/// The commands of a log, with their parameters (pixel bytes after RAMWR included).
fn commands(log: &[SpiEv]) -> Vec<(u8, Vec<u8>)> {
    let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut dc = true;
    for ev in log {
        match ev {
            SpiEv::Dc(level) => dc = *level,
            SpiEv::Write(b) if !dc => out.push((b[0], Vec::new())),
            SpiEv::Write(b) => out.last_mut().unwrap().1.extend_from_slice(b),
            _ => {}
        }
    }
    out
}

#[test]
fn command_with_data_is_one_chip_select() {
    let rec = SpiRec::default();
    block_on(lcd(&rec, CORE2).command(0xB6, &[0x08, 0x82, 0x1D, 0x04])).unwrap();
    assert_eq!(rec.log(), framed(0xB6, &[0x08, 0x82, 0x1D, 0x04]));
}

#[test]
fn command_without_data_writes_no_empty_buffer() {
    let rec = SpiRec::default();
    block_on(lcd(&rec, CORE2).display_on()).unwrap();
    assert_eq!(rec.log(), framed(0x29, &[]));
    rec.clear();
    block_on(lcd(&rec, CORE2).display_off()).unwrap();
    assert_eq!(rec.log(), framed(0x28, &[]));
}

#[test]
fn core2_init_is_the_bytes_the_firmware_has_always_sent() {
    let rec = SpiRec::default();
    let delay = CountDelay::default();
    block_on(lcd(&rec, CORE2).init(&CORE2_SEQ, &mut delay.clone())).unwrap();
    // written out independently of the table: M5GFX's ILI9342 list for the Core2
    let expected: [(u8, &[u8]); 13] = [
        (0xC8, &[0xFF, 0x93, 0x42]),
        (0xC0, &[0x12, 0x12]),
        (0xC1, &[0x03]),
        (0xC5, &[0xF2]),
        (0xB0, &[0xE0]),
        (0xF6, &[0x01, 0x00, 0x00]),
        (
            0xE0,
            &[
                0x00, 0x0C, 0x11, 0x04, 0x11, 0x08, 0x37, 0x89, 0x4C, 0x06, 0x0C, 0x0A, 0x2E, 0x34,
                0x0F,
            ],
        ),
        (
            0xE1,
            &[
                0x00, 0x0B, 0x11, 0x05, 0x13, 0x09, 0x33, 0x67, 0x48, 0x07, 0x0E, 0x0B, 0x2E, 0x33,
                0x0F,
            ],
        ),
        (0xB6, &[0x08, 0x82, 0x1D, 0x04]),
        (0x3A, &[0x55]),
        (0x36, &[0x08]),
        (0x21, &[]),
        (0x11, &[]),
    ];
    let want: Vec<SpiEv> = expected.iter().flat_map(|(c, d)| framed(*c, d)).collect();
    assert_eq!(rec.log(), want);
    assert_eq!(delay.total_ms(), 120);
}

#[test]
fn soft_reset_then_init_without_inversion_sends_invoff() {
    let rec = SpiRec::default();
    let delay = CountDelay::default();
    let p = Panel {
        invert: false,
        madctl: madctl::MV | madctl::MX,
        ..CORE2
    };
    let mut d = lcd(&rec, p);
    block_on(d.soft_reset(&mut delay.clone())).unwrap();
    block_on(d.init(&seq(&[], &p), &mut delay.clone())).unwrap();
    let got: Vec<u8> = commands(&rec.log()).iter().map(|(c, _)| *c).collect();
    assert_eq!(
        got,
        [
            cmd::SWRESET,
            cmd::COLMOD,
            cmd::MADCTL,
            cmd::INVOFF,
            cmd::SLPOUT
        ]
    );
    assert_eq!(commands(&rec.log())[2].1, [0x60]);
    assert_eq!(delay.total_ms(), 240);
}

#[test]
fn a_table_that_wakes_the_controller_has_no_second_sleep_out_and_its_waits_count() {
    const T: &[Cmd] = &[
        Cmd::wait(cmd::SLPOUT, &[], 100),
        Cmd::new(0xB0, &[0x00, 0xF0]),
        Cmd::wait(cmd::NORON, &[], 10),
    ];
    let rec = SpiRec::default();
    let delay = CountDelay::default();
    block_on(lcd(&rec, CORE2).init(&seq(T, &CORE2), &mut delay.clone())).unwrap();
    let got: Vec<u8> = commands(&rec.log()).iter().map(|(c, _)| *c).collect();
    assert_eq!(got, [0x11, 0xB0, 0x13, 0x3A, 0x36, 0x21]);
    assert_eq!(delay.total_ms(), 110);
}

#[test]
fn write_pixels_sets_the_window_then_one_chip_select_for_all_chunks() {
    let rec = SpiRec::default();
    let a = [0x11u8; 6];
    let b = [0x22u8; 4];
    let c = [0x33u8; 2];
    // x 300..319, y 200..239: high bytes in use
    block_on(lcd(&rec, CORE2).write_pixels(300, 200, 20, 40, [&a[..], &b[..], &c[..]])).unwrap();
    let mut want = framed(0x2A, &[0x01, 0x2C, 0x01, 0x3F]);
    want.extend(framed(0x2B, &[0x00, 0xC8, 0x00, 0xEF]));
    want.extend([
        SpiEv::Cs(false),
        SpiEv::Dc(false),
        SpiEv::Write(vec![0x2C]),
        SpiEv::Dc(true),
        SpiEv::Write(a.to_vec()),
        SpiEv::Write(b.to_vec()),
        SpiEv::Write(c.to_vec()),
        SpiEv::Flush,
        SpiEv::Cs(true),
    ]);
    assert_eq!(rec.log(), want);
}

#[test]
fn the_window_is_shifted_by_the_offsets() {
    // a 240 x 280 glass at row 20 of a 240 x 320 RAM, and a 135 x 240 one at 52 / 40
    let rec = SpiRec::default();
    let p = Panel {
        width: 240,
        height: 280,
        x_offset: 0,
        y_offset: 20,
        ..CORE2
    };
    block_on(lcd(&rec, p).begin_pixels(0, 0, 240, 280)).unwrap();
    let cmds = commands(&rec.log());
    assert_eq!(cmds[0], (0x2A, vec![0, 0, 0, 239]));
    assert_eq!(cmds[1], (0x2B, vec![0, 20, 0x01, 0x2B]));
    let rec = SpiRec::default();
    let p = Panel {
        width: 135,
        height: 240,
        x_offset: 52,
        y_offset: 40,
        ..CORE2
    };
    block_on(lcd(&rec, p).begin_pixels(134, 239, 1, 1)).unwrap();
    let cmds = commands(&rec.log());
    assert_eq!(cmds[0], (0x2A, vec![0, 186, 0, 186]));
    assert_eq!(cmds[1], (0x2B, vec![1, 23, 1, 23]));
}

#[test]
fn write_pixels_of_one_pixel_has_equal_bounds() {
    let rec = SpiRec::default();
    block_on(lcd(&rec, CORE2).write_pixels(0, 0, 1, 1, [&[0xF8u8, 0x00][..]])).unwrap();
    let log = rec.log();
    assert_eq!(log[4], SpiEv::Write(vec![0, 0, 0, 0]));
    assert_eq!(log[11], SpiEv::Write(vec![0, 0, 0, 0]));
}

#[test]
fn spi_error_in_a_command_raises_cs() {
    let rec = SpiRec::default();
    rec.fail_write_at(1); // the parameters
    assert_eq!(
        block_on(lcd(&rec, CORE2).command(0xC1, &[0x03])),
        Err(Error::Spi(BusFault))
    );
    assert_eq!(
        rec.log(),
        vec![
            SpiEv::Cs(false),
            SpiEv::Dc(false),
            SpiEv::Write(vec![0xC1]),
            SpiEv::Dc(true),
            SpiEv::Cs(true),
        ]
    );
}

#[test]
fn spi_error_on_the_command_byte_raises_cs() {
    let rec = SpiRec::default();
    rec.fail_write_at(0);
    assert_eq!(
        block_on(lcd(&rec, CORE2).display_on()),
        Err(Error::Spi(BusFault))
    );
    assert_eq!(
        rec.log(),
        vec![SpiEv::Cs(false), SpiEv::Dc(false), SpiEv::Cs(true)]
    );
}

#[test]
fn spi_error_in_the_pixels_raises_cs_and_stops() {
    let rec = SpiRec::default();
    // CASET: 2 writes, RASET: 2, RAMWR: 1, first chunk: 1; the second chunk fails
    rec.fail_write_at(6);
    let chunks = [&[1u8, 2][..], &[3, 4][..], &[5, 6][..]];
    assert_eq!(
        block_on(lcd(&rec, CORE2).write_pixels(0, 0, 3, 1, chunks)),
        Err(Error::Spi(BusFault))
    );
    let log = rec.log();
    assert_eq!(
        &log[log.len() - 3..],
        &[SpiEv::Dc(true), SpiEv::Write(vec![1, 2]), SpiEv::Cs(true)]
    );
    assert!(!log.contains(&SpiEv::Write(vec![5, 6])));
}

#[test]
fn spi_error_in_init_stops_before_any_wait() {
    let rec = SpiRec::default();
    let delay = CountDelay::default();
    rec.fail_write_at(3); // the second command's byte
    assert_eq!(
        block_on(lcd(&rec, CORE2).init(&CORE2_SEQ, &mut delay.clone())),
        Err(Error::Spi(BusFault))
    );
    assert_eq!(delay.total_ms(), 0);
    assert_eq!(rec.log().last(), Some(&SpiEv::Cs(true)));
}

#[test]
fn release_gives_the_parts_back() {
    let rec = SpiRec::default();
    let (bus, cs, dc) = lcd(&rec, CORE2).release();
    let mut d = DcsSpi::new(bus, cs, dc, &CORE2);
    block_on(d.display_on()).unwrap();
    assert_eq!(rec.log().len(), 6);
}

#[test]
fn pixels_in_three_steps_are_the_same_bytes() {
    let (one, three) = (SpiRec::default(), SpiRec::default());
    let rows: [&[u8]; 2] = [&[1, 2, 3, 4], &[5, 6, 7, 8]];
    block_on(lcd(&one, CORE2).write_pixels(10, 20, 2, 2, rows)).unwrap();
    let mut d = lcd(&three, CORE2);
    block_on(d.begin_pixels(10, 20, 2, 2)).unwrap();
    for r in rows {
        block_on(d.pixels(r)).unwrap();
    }
    block_on(d.end_pixels()).unwrap();
    assert_eq!(one.log(), three.log());
    // a failed write raises CS
    let rec = SpiRec::default();
    let mut d = lcd(&rec, CORE2);
    block_on(d.begin_pixels(0, 0, 1, 1)).unwrap();
    rec.fail_write_at(0);
    assert_eq!(block_on(d.pixels(&[0, 0])), Err(Error::Spi(BusFault)));
    assert_eq!(rec.log().last(), Some(&SpiEv::Cs(true)));
}

const TABLES: &[(&str, &[Cmd])] = &[
    ("ILI9342C", init::ILI9342C),
    ("ILI9341", init::ILI9341),
    ("ST7789", init::ST7789),
    ("ST7796", init::ST7796),
    ("NV3030B", init::NV3030B),
    ("ST7735S", init::ST7735S),
    ("GC9107", init::GC9107),
    ("GC9309NA", init::GC9309NA),
    ("NV3023", init::NV3023),
    ("JD9853", init::JD9853),
    ("GC9A01", init::GC9A01),
    ("GC9D01N", init::GC9D01N),
];

#[test]
fn tables_leave_what_the_panel_says_to_the_driver() {
    use cmd::*;
    for (name, table) in TABLES {
        assert!(!table.is_empty(), "{name}");
        for c in *table {
            let own = [
                SWRESET, MADCTL, INVON, INVOFF, DISPON, CASET, RASET, RAMWR, TEON,
            ];
            assert!(!own.contains(&c.cmd), "{name}: {:#04x}", c.cmd);
            // the vendor's COLMOD in NV3023's open vendor range is the one exception
            assert!(c.cmd != COLMOD || *name == "NV3023", "{name}: COLMOD");
        }
    }
}

#[test]
fn every_table_ends_awake_and_the_wait_after_sleep_out_is_long_enough() {
    for (name, table) in TABLES {
        let rec = SpiRec::default();
        let delay = CountDelay::default();
        block_on(lcd(&rec, CORE2).init(&seq(table, &CORE2), &mut delay.clone())).unwrap();
        let cmds = commands(&rec.log());
        let n = cmds.iter().filter(|(c, _)| *c == cmd::SLPOUT).count();
        assert!(n >= 1, "{name}");
        // a sleep out of the table carries its wait (at least the 80 ms GalaxyCore asks for)
        for c in table.iter().filter(|c| c.cmd == cmd::SLPOUT) {
            assert!(c.ms >= 80, "{name}");
        }
        // the last commands are the driver's: COLMOD, MADCTL, the inversion, and sleep out
        // only when the table has none
        let codes: Vec<u8> = cmds.iter().map(|(c, _)| *c).collect();
        let tail: &[u8] = if table.iter().any(|c| c.cmd == cmd::SLPOUT) {
            &[0x3A, 0x36, 0x21]
        } else {
            &[0x3A, 0x36, 0x21, 0x11]
        };
        assert!(codes.ends_with(tail), "{name}: {codes:x?}");
    }
}

#[test]
fn the_compile_time_sequence_is_the_runtime_one() {
    assert_eq!(CORE2_SEQ.len(), init::ILI9342C.len() + 4);
    assert_eq!(&CORE2_SEQ[..], &seq(init::ILI9342C, &CORE2)[..]);
    // the MADCTL parameter is the panel's, whatever its value
    for m in [0x00, 0x08, 0x60, 0xA8, 0xFF] {
        let s = seq(init::ILI9342C, &Panel { madctl: m, ..CORE2 });
        let c = s[init::ILI9342C.len() + 1];
        assert_eq!((c.cmd, c.data), (cmd::MADCTL, &[m][..]));
    }
}
