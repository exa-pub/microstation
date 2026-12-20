use ili9342c::{cmd, Error, Ili9342c, INIT};
use testkit::{block_on, BusFault, CountDelay, SpiEv, SpiRec};

fn lcd(rec: &SpiRec) -> Ili9342c<testkit::RecSpi, testkit::RecPin, testkit::RecPin> {
    Ili9342c::new(rec.bus(), rec.cs(), rec.dc())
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

#[test]
fn command_with_data_is_one_chip_select() {
    let rec = SpiRec::default();
    let mut d = lcd(&rec);
    block_on(d.command(0xB6, &[0x08, 0x82, 0x1D, 0x04])).unwrap();
    assert_eq!(rec.log(), framed(0xB6, &[0x08, 0x82, 0x1D, 0x04]));
}

#[test]
fn command_without_data_writes_no_empty_buffer() {
    let rec = SpiRec::default();
    let mut d = lcd(&rec);
    block_on(d.display_on()).unwrap();
    assert_eq!(rec.log(), framed(0x29, &[]));
}

#[test]
fn init_sends_the_table_in_order_then_waits_120_ms() {
    let rec = SpiRec::default();
    let mut d = lcd(&rec);
    let delay = CountDelay::default();
    block_on(d.init(&mut delay.clone())).unwrap();
    // the bytes of the panel set-up the firmware sends today, written out independently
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
    assert_eq!(INIT.len(), expected.len());
    let want: Vec<SpiEv> = expected.iter().flat_map(|(c, d)| framed(*c, d)).collect();
    assert_eq!(rec.log(), want);
    assert_eq!(delay.total_ms(), 120);
    // the display is not switched on by init
    assert!(!rec.log().contains(&SpiEv::Write(vec![cmd::DISPON])));
}

#[test]
fn write_pixels_sets_the_window_then_one_chip_select_for_all_chunks() {
    let rec = SpiRec::default();
    let mut d = lcd(&rec);
    let a = [0x11u8; 6];
    let b = [0x22u8; 4];
    let c = [0x33u8; 2];
    // x 300..319, y 200..239: high bytes in use
    block_on(d.write_pixels(300, 200, 20, 40, [&a[..], &b[..], &c[..]])).unwrap();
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
fn write_pixels_of_one_pixel_has_equal_bounds() {
    let rec = SpiRec::default();
    let mut d = lcd(&rec);
    block_on(d.write_pixels(0, 0, 1, 1, [&[0xF8u8, 0x00][..]])).unwrap();
    let log = rec.log();
    assert_eq!(log[4], SpiEv::Write(vec![0, 0, 0, 0]));
    assert_eq!(log[11], SpiEv::Write(vec![0, 0, 0, 0]));
}

#[test]
fn spi_error_in_a_command_raises_cs() {
    let rec = SpiRec::default();
    let mut d = lcd(&rec);
    rec.fail_write_at(1); // the parameters
    assert_eq!(
        block_on(d.command(0xC1, &[0x03])),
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
    let mut d = lcd(&rec);
    rec.fail_write_at(0);
    assert_eq!(block_on(d.display_on()), Err(Error::Spi(BusFault)));
    assert_eq!(
        rec.log(),
        vec![SpiEv::Cs(false), SpiEv::Dc(false), SpiEv::Cs(true)]
    );
}

#[test]
fn spi_error_in_the_pixels_raises_cs_and_stops() {
    let rec = SpiRec::default();
    let mut d = lcd(&rec);
    // CASET: 2 writes, RASET: 2, RAMWR: 1, first chunk: 1; the second chunk fails
    rec.fail_write_at(6);
    let chunks = [&[1u8, 2][..], &[3, 4][..], &[5, 6][..]];
    assert_eq!(
        block_on(d.write_pixels(0, 0, 3, 1, chunks)),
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
fn spi_error_in_init_stops_before_the_delay() {
    let rec = SpiRec::default();
    let mut d = lcd(&rec);
    let delay = CountDelay::default();
    rec.fail_write_at(3); // the second command's byte
    assert_eq!(
        block_on(d.init(&mut delay.clone())),
        Err(Error::Spi(BusFault))
    );
    assert_eq!(delay.total_ms(), 0);
    assert_eq!(rec.log().last(), Some(&SpiEv::Cs(true)));
}

#[test]
fn release_gives_the_parts_back() {
    let rec = SpiRec::default();
    let (bus, cs, dc) = lcd(&rec).release();
    let mut d = Ili9342c::new(bus, cs, dc);
    block_on(d.display_on()).unwrap();
    assert_eq!(rec.log().len(), 6);
}

#[test]
fn pixels_in_three_steps_are_the_same_bytes() {
    let (one, three) = (SpiRec::default(), SpiRec::default());
    let rows: [&[u8]; 2] = [&[1, 2, 3, 4], &[5, 6, 7, 8]];
    block_on(lcd(&one).write_pixels(10, 20, 2, 2, rows)).unwrap();
    let mut d = lcd(&three);
    block_on(d.begin_pixels(10, 20, 2, 2)).unwrap();
    for r in rows {
        block_on(d.pixels(r)).unwrap();
    }
    block_on(d.end_pixels()).unwrap();
    assert_eq!(one.log(), three.log());
    // a failed write raises CS
    let rec = SpiRec::default();
    let mut d = lcd(&rec);
    block_on(d.begin_pixels(0, 0, 1, 1)).unwrap();
    rec.fail_write_at(0);
    assert_eq!(block_on(d.pixels(&[0, 0])), Err(Error::Spi(BusFault)));
    assert_eq!(rec.log().last(), Some(&SpiEv::Cs(true)));
}
